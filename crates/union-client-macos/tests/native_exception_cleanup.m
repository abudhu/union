// Standalone, app-local fault tests. Never creates NSApplication or an NSWindow.
// Include the shipping implementation, but instrument real CoreMedia creates and
// releases only in this test translation unit. No runtime/environment fault seam.
#import <AppKit/AppKit.h>
#import <AVFoundation/AVFoundation.h>
#import <QuartzCore/QuartzCore.h>
#import <VideoToolbox/VideoToolbox.h>
#include <os/lock.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static CMVideoFormatDescriptionRef tracked_format;
static CMSampleBufferRef tracked_sample;
static unsigned format_creates, format_releases, sample_creates, sample_releases;
static unsigned pixel_final_releases, failures;

static void check(BOOL condition, const char *message);
static void fault(void);
static void output_callback(void *, void *, OSStatus, VTDecodeInfoFlags, CVImageBufferRef, CMTime, CMTime);
static CFTypeRef shim_session, shim_format;
static void *shim_decoder;
static CMSampleBufferRef shim_sample;
static CVPixelBufferRef shim_interrupted_image;
static unsigned decoder_stage, decoder_callbacks;
static OSStatus wait_result;
static BOOL throw_after_drain;
static const uint8_t expected_bytes[] = {17, 26, 42}; // storage test, not a coded sample

static OSStatus shim_decode(VTDecompressionSessionRef session, CMSampleBufferRef sample,
                            VTDecodeFrameFlags flags, void *source, VTDecodeInfoFlags *out) {
    check(session == shim_session && decoder_stage == 0, "submit used the live native wrapper");
    check(flags == kVTDecodeFrame_EnableAsynchronousDecompression && !source && !out,
          "submit enables async decode without temporal reordering");
    shim_sample = (CMSampleBufferRef)CFRetain(sample);
    decoder_stage = 1;
    return noErr;
}
static OSStatus shim_wait(VTDecompressionSessionRef session) {
    check(session == shim_session && decoder_stage == 1, "drain after submit, before invalidate");
    decoder_stage = 2;
    uint8_t actual[sizeof(expected_bytes)] = {0};
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(shim_sample);
    OSStatus status = CMBlockBufferCopyDataBytes(block, 0, sizeof(actual), actual);
    check(status == noErr && !memcmp(actual, expected_bytes, sizeof(actual)),
          "CoreMedia owns original compressed bytes after caller mutation");
    CMTime pts = CMSampleBufferGetPresentationTimeStamp(shim_sample);
    CMTime duration = CMSampleBufferGetDuration(shim_sample);
    check(pts.value == 89123 && pts.timescale == 1000000 && duration.value == 33334 && duration.timescale == 1000000,
          "actual sample carries exact microsecond PTS/duration");
    if (shim_interrupted_image) {
        output_callback(shim_decoder, NULL, noErr, kVTDecodeInfo_Asynchronous | kVTDecodeInfo_FrameInterrupted,
                        shim_interrupted_image, pts, duration);
    } else {
        output_callback(shim_decoder, NULL, -9, kVTDecodeInfo_Asynchronous, NULL, pts, duration);
    }
    CFRelease(shim_sample); shim_sample = NULL;
    if (throw_after_drain) fault();
    return wait_result;
}
static void shim_invalidate(VTDecompressionSessionRef session) {
    check(session == shim_session && decoder_stage == 2 && decoder_callbacks == 1,
          "invalidate only after the drain callback returns, even if wait failed");
    decoder_stage = 3;
}


static OSStatus tracked_format_create(CFAllocatorRef allocator, CVImageBufferRef image,
                                       CMVideoFormatDescriptionRef *out) {
    OSStatus status = CMVideoFormatDescriptionCreateForImageBuffer(allocator, image, out);
    if (*out) { tracked_format = *out; ++format_creates; }
    return status;
}
static OSStatus tracked_sample_create(CFAllocatorRef allocator, CVImageBufferRef image,
                                       CMVideoFormatDescriptionRef format,
                                       const CMSampleTimingInfo *timing, CMSampleBufferRef *out) {
    OSStatus status = CMSampleBufferCreateReadyWithImageBuffer(allocator, image, format, timing, out);
    if (*out) { tracked_sample = *out; ++sample_creates; }
    return status;
}
static void tracked_release(CFTypeRef object) {
    if (object == tracked_format) ++format_releases;
    if (object == tracked_sample) ++sample_releases;
    if (object == shim_session) {
        check(decoder_stage == 3, "session released only after invalidate");
        decoder_stage = 4;
    }
    if (object == shim_format) {
        check(decoder_stage == 4, "format released after the session");
        decoder_stage = 5;
    }
    CFRelease(object);
}

typedef struct {
    os_unfair_lock_t gate;
    unsigned now, cutoff, resumeAt, beforeResume, sampled;
    unsigned snapshotUnlocks, reads;
    bool sampledOutsideGate;
} FocusTestClock;

static _Thread_local FocusTestClock *focus_snapshot_clock;
static os_unfair_lock_t focus_test_snapshot_gate;
static void (^focus_test_after_snapshot)(void);

static void focus_test_unlock(os_unfair_lock_t gate) {
    os_unfair_lock_unlock(gate);
    // Advance only the armed fixture's clock after the real snapshot unlocks,
    // before it returns to effect admission. Leave the stamp/lock untouched.
    FocusTestClock *clock = focus_snapshot_clock;
    if (clock && clock->gate == gate) {
        ++clock->snapshotUnlocks;
        clock->beforeResume = clock->now;
        clock->now = clock->resumeAt;
    }
    if (gate == focus_test_snapshot_gate) {
        focus_test_snapshot_gate = NULL;
        focus_test_after_snapshot();
    }
}

// Invoke the full production pump, but replace its application and its two
// native servicing calls in this test TU. No real events or application exist.
static NSApplication *focus_pump_application;
static unsigned focus_runloop_turns, focus_transaction_flushes;

static SInt32 focus_test_runloop(CFRunLoopMode mode, CFTimeInterval seconds, Boolean oneSource) {
    check(focus_pump_application && CFEqual(mode, kCFRunLoopDefaultMode) && seconds == 0 && oneSource,
          "focus pump services just one nonwaiting default-mode run-loop turn");
    ++focus_runloop_turns;
    return kCFRunLoopRunFinished;
}

@interface FocusTestTransaction : NSObject
+ (void)flush;
@end
@implementation FocusTestTransaction
+ (void)flush {
    check(focus_pump_application != nil, "transaction flush is isolated to the fake pump");
    ++focus_transaction_flushes;
}
@end

#define CMVideoFormatDescriptionCreateForImageBuffer tracked_format_create
#define CMSampleBufferCreateReadyWithImageBuffer tracked_sample_create
#define CFRelease tracked_release
#define VTDecompressionSessionDecodeFrame shim_decode
#define VTDecompressionSessionWaitForAsynchronousFrames shim_wait
#define VTDecompressionSessionInvalidate shim_invalidate
#define os_unfair_lock_unlock focus_test_unlock
#define NSApp (focus_pump_application)
#define CFRunLoopRunInMode focus_test_runloop
#define CATransaction FocusTestTransaction
#include "../native/probe.m"
#undef CATransaction
#undef CFRunLoopRunInMode
#undef NSApp
#undef os_unfair_lock_unlock
#undef VTDecompressionSessionInvalidate
#undef VTDecompressionSessionWaitForAsynchronousFrames
#undef VTDecompressionSessionDecodeFrame
#undef CFRelease
#undef CMSampleBufferCreateReadyWithImageBuffer
#undef CMVideoFormatDescriptionCreateForImageBuffer

static void check(BOOL condition, const char *message) {
    if (!condition) { ++failures; fprintf(stderr, "FAIL: %s\n", message); }
}
static void fault(void) {
    [NSException raise:@"UnionIsolatedTestFault" format:@"synthetic owned-object fault"];
}
static void release_pixels(void *context, const void *bytes) {
    (void)context;
    ++pixel_final_releases;
    free((void *)bytes);
}

static unsigned enqueue_calls, flush_calls, detach_calls, order_out_calls, close_calls;
static unsigned removal_calls;
static unsigned owner_deallocs, layer_deallocs, window_deallocs, renderer_deallocs;
static unsigned destroy_faults;
enum { FlushFault = 1, DetachFault = 2, OrderOutFault = 4, CloseFault = 8 };

// NSObject doubles expose the exact SDK signatures without constructing renderers,
// layers or UI windows. The actual CMSampleBuffer/CVPixelBuffer remain native.
@interface UnionTestRenderer : NSObject
@property BOOL throwEnqueue;
@property BOOL throwStatus;
@property BOOL ready;
@property BOOL blocked;
@property CMTime expectedPTS;
@property CMTime expectedDuration;
@property(copy) void (^pendingRemoval)(void);
- (BOOL)isReadyForMoreMediaData;
- (BOOL)requiresFlushToResumeDecoding;
- (AVQueuedSampleBufferRenderingStatus)status;
- (void)enqueueSampleBuffer:(CMSampleBufferRef)sample;
- (void)flush;
@end
@implementation UnionTestRenderer
- (BOOL)isReadyForMoreMediaData { return self.ready; }
- (BOOL)requiresFlushToResumeDecoding { return self.blocked; }
- (AVQueuedSampleBufferRenderingStatus)status {
    if (self.throwStatus) fault();
    return AVQueuedSampleBufferRenderingStatusRendering;
}
- (void)enqueueSampleBuffer:(CMSampleBufferRef)sample {
    ++enqueue_calls;
    check(sample && CFGetTypeID(sample) == CMSampleBufferGetTypeID(), "enqueue received real CMSampleBuffer");
    check(CMSampleBufferGetImageBuffer(sample) != NULL, "sample owns a real pixel buffer");
    CMTime pts = CMSampleBufferGetPresentationTimeStamp(sample);
    CMTime duration = CMSampleBufferGetDuration(sample);
    check(pts.value == self.expectedPTS.value && pts.timescale == self.expectedPTS.timescale,
          "renderer sample preserves decoded PTS and timescale");
    check(duration.value == self.expectedDuration.value && duration.timescale == self.expectedDuration.timescale,
          "renderer sample preserves exact duration independently of the PTS scale");
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    check(attachments && CFArrayGetCount(attachments) == 1 &&
          CFDictionaryGetValue(CFArrayGetValueAtIndex(attachments, 0),
                               kCMSampleAttachmentKey_DisplayImmediately) == kCFBooleanTrue,
          "renderer sample requests immediate display");
    if (self.throwEnqueue) fault();
}
- (void)flush { ++flush_calls; if (destroy_faults & FlushFault) fault(); }
- (void)flushWithRemovalOfDisplayedImage:(BOOL)remove completionHandler:(void (^)(void))handler {
    check(remove && handler, "flush requests displayed-image removal with a completion handler");
    ++removal_calls;
    self.pendingRemoval = handler;
    if (destroy_faults & FlushFault) fault(); // API may throw after taking the block.
}
- (void)dealloc { ++renderer_deallocs; }
@end

@interface UnionTestLayer : NSObject
@property(strong) UnionTestRenderer *renderer;
- (AVSampleBufferVideoRenderer *)sampleBufferRenderer;
- (void)removeFromSuperlayer;
@end
@implementation UnionTestLayer
- (AVSampleBufferVideoRenderer *)sampleBufferRenderer { return (id)self.renderer; }
- (void)removeFromSuperlayer { ++detach_calls; if (destroy_faults & DetachFault) fault(); }
- (void)dealloc { ++layer_deallocs; }
@end

@interface UnionTestWindow : NSObject
- (void)orderOut:(id)sender;
- (void)close;
@end
@implementation UnionTestWindow
- (void)orderOut:(id)sender { (void)sender; ++order_out_calls; if (destroy_faults & OrderOutFault) fault(); }
- (void)close { ++close_calls; if (destroy_faults & CloseFault) fault(); }
- (void)dealloc { ++window_deallocs; }
@end

// SDK-shaped geometry and layer doubles; no WindowServer or AV renderer.
@interface UnionTestChromeLayer : UnionTestLayer
@property NSRect frame;
@property(weak) CALayer *superlayer;
@end

@interface UnionTestBacking : NSObject
@property(strong) UnionTestChromeLayer *child;
- (void)addSublayer:(CALayer *)layer;
@end
@implementation UnionTestChromeLayer
- (void)removeFromSuperlayer {
    [super removeFromSuperlayer];
    UnionTestBacking *backing = (id)self.superlayer;
    backing.child = nil;
    self.superlayer = nil;
}
@end
@implementation UnionTestBacking
- (void)addSublayer:(CALayer *)layer {
    self.child = (id)layer;
    self.child.superlayer = (id)self;
}
@end

@interface UnionTestChromeView : NSObject
@property NSRect bounds;
@property BOOL wantsLayer;
@property(strong) CALayer *layer;
- (NSRect)convertRect:(NSRect)rect toView:(NSView *)view;
@end
@implementation UnionTestChromeView
- (instancetype)init {
    self = [super init];
    if (self) self.layer = (id)[UnionTestBacking new];
    return self;
}
- (void)layoutSubtreeIfNeeded {}
- (NSRect)convertRect:(NSRect)rect toView:(NSView *)view {
    check(view == nil, "convert content bounds to window coordinates");
    return rect;
}
@end

@interface UnionTestScreen : NSObject
@property NSRect visibleFrame;
@end
@implementation UnionTestScreen
@end

static const CGFloat test_title_height = 29.25;
@interface UnionTestChromeWindow : UnionTestWindow
@property NSRect frame;
@property(nonatomic) NSWindowStyleMask styleMask;
@property(getter=isVisible) BOOL visible;
@property(strong) NSScreen *screen;
@property(strong) NSView *contentView;
@property(copy) NSString *title;
@property NSSize minSize;
@property BOOL replaceView;
@property BOOL adjustFrame;
@property BOOL badFrame;
@property(getter=isKeyWindow) BOOL keyWindow;
@property(weak) NSResponder *firstResponder;
@property CGFloat backingScaleFactor;
@property(weak) id delegate;
@property NSWindowCollectionBehavior collectionBehavior;
@property BOOL throwStyle;
@property unsigned styleChanges;
+ (NSRect)contentRectForFrameRect:(NSRect)rect styleMask:(NSWindowStyleMask)style;
+ (NSRect)frameRectForContentRect:(NSRect)rect styleMask:(NSWindowStyleMask)style;
+ (CGFloat)minFrameWidthWithTitle:(NSString *)title styleMask:(NSWindowStyleMask)style;
- (void)setFrame:(NSRect)rect display:(BOOL)display;
- (NSRect)convertRectToScreen:(NSRect)rect;
@end
@implementation UnionTestChromeWindow
@synthesize styleMask = _styleMask;
+ (NSRect)contentRectForFrameRect:(NSRect)rect styleMask:(NSWindowStyleMask)style {
    if (style & NSWindowStyleMaskTitled) rect.size.height -= test_title_height;
    return rect;
}
+ (NSRect)frameRectForContentRect:(NSRect)rect styleMask:(NSWindowStyleMask)style {
    if (style & NSWindowStyleMaskTitled) rect.size.height += test_title_height;
    return rect;
}
+ (CGFloat)minFrameWidthWithTitle:(NSString *)title styleMask:(NSWindowStyleMask)style {
    check(title != nil && style & NSWindowStyleMaskTitled, "preflight queries the destination titled style");
    return 100;
}
- (void)setStyleMask:(NSWindowStyleMask)style {
    _styleMask = style;
    ++self.styleChanges;
    if (self.replaceView) {
        self.contentView = (id)[UnionTestChromeView new];
        self.firstResponder = nil;
    }
    // AppKit can synchronously notify while the replacement has no bounds.
    [self.delegate windowDidResize:[NSNotification notificationWithName:NSWindowDidResizeNotification object:self]];
    if (self.throwStyle) fault(); // A setter may throw after partial mutation.
}
- (BOOL)makeFirstResponder:(NSResponder *)responder {
    self.firstResponder = responder;
    return YES;
}
- (void)setFrame:(NSRect)rect display:(BOOL)display {
    check(!display, "do not draw a partially transitioned window");
    if (self.adjustFrame) rect.size.width -= 1;
    if (self.badFrame) rect.size.width = 0;
    self.frame = rect;
    NSRect local = NSMakeRect(0, 0, rect.size.width, rect.size.height);
    self.contentView.bounds = [[self class] contentRectForFrameRect:local styleMask:self.styleMask];
    [self.delegate windowDidResize:[NSNotification notificationWithName:NSWindowDidResizeNotification object:self]];
}
- (NSRect)convertRectToScreen:(NSRect)rect {
    return NSOffsetRect(rect, self.frame.origin.x, self.frame.origin.y);
}
- (void)orderOut:(id)sender { [super orderOut:sender]; self.visible = NO; }
- (void)close { [super close]; self.visible = NO; }
@end

static void border_toggle_preserves_content_rect(void) {
    destroy_faults = 0;
    unsigned flushes = flush_calls, removals = removal_calls;
    UnionProbeWindow *owner = [UnionProbeWindow new];
    owner.stream = YES;
    UnionTestChromeWindow *window = [UnionTestChromeWindow new];
    owner.window = (id)window;
    window.title = @"Union — View only";
    UnionTestScreen *screen = [UnionTestScreen new];
    screen.visibleFrame = NSMakeRect(-811.75, 120.5, 800.5, 500.5);
    window.screen = (id)screen;
    window.visible = YES;
    NSWindowStyleMask titled = NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskResizable;
    NSRect envelope = NSMakeRect(-411.5, 120.5, 400.25, 500.5);
    NSRect video = [UnionTestChromeWindow contentRectForFrameRect:envelope styleMask:titled];
    for (unsigned left = 0; left < 2; ++left) {
        NSRect half = left ? NSOffsetRect(envelope, -400.25, 0) : envelope;
        NSRect content = NSZeroRect, startup = NSZeroRect;
        check(initial_live_geometry([UnionTestChromeWindow class], screen.visibleFrame, half, YES, &content, &startup) &&
              NSEqualRects(startup, half) && NSEqualRects(content, half),
              "either paired half fills the desktop up to the menu bar");
        check(initial_live_geometry([UnionTestChromeWindow class], screen.visibleFrame, half, NO, &content, &startup) &&
              NSEqualRects(startup, NSMakeRect(half.origin.x, video.origin.y, video.size.width, video.size.height)) &&
              NSEqualRects(content, startup), "probe still reserves chrome headroom");
    }
    window.contentView = (id)[UnionTestChromeView new];
    [window setFrame:video display:NO];
    UnionTestChromeLayer *layer = [UnionTestChromeLayer new];
    layer.renderer = [UnionTestRenderer new];
    owner.layer = (id)layer;
    window.contentView.wantsLayer = YES;
    [window.contentView.layer addSublayer:(id)layer];
    layer.frame = window.contentView.bounds;
    owner.fillsUsableHeight = YES;
    [window setFrame:envelope display:NO];
    toggle_live_chrome(owner);
    check(window.visible && window.styleMask == titled && NSEqualRects(window.frame, envelope) &&
          NSEqualRects([window convertRectToScreen:window.contentView.bounds], video),
          "adding chrome to a docked window takes space inside its half");
    toggle_live_chrome(owner);
    check(window.visible && window.styleMask == NSWindowStyleMaskBorderless &&
          NSEqualRects([window convertRectToScreen:window.contentView.bounds], envelope),
          "removing chrome restores the full usable height");
    owner.fillsUsableHeight = NO;
    [window setFrame:video display:NO];
    NSView *original = window.contentView;
    UnionTestBacking *old_backing = (id)original.layer;

    toggle_live_chrome(owner);
    check(window.styleMask == titled, "a trial without a display owner cannot minimize into an accidental close");
    check(NSEqualRects([window convertRectToScreen:window.contentView.bounds], video),
          "border_toggle_preserves_content_rect: adding chrome preserves global content rect");
    check(NSEqualRects(window.frame, envelope), "initial titled frame uses the title-bar headroom");
    check(window.contentView == original && layer.superlayer == original.layer && owner.layer == (id)layer,
          "same content view does not lose its retained layer");

    // Establish the expected titled frame independently of the first assertion,
    // so keeping the old outer frame fails in each direction on its own.
    [window setFrame:envelope display:NO];
    window.replaceView = YES;
    toggle_live_chrome(owner);
    check(window.styleMask == NSWindowStyleMaskBorderless, "titled becomes borderless");
    check(NSEqualRects([window convertRectToScreen:window.contentView.bounds], video),
          "border_toggle_preserves_content_rect: removing chrome preserves global content rect");
    check(window.contentView != original && window.contentView.wantsLayer &&
          layer.superlayer == window.contentView.layer && owner.layer == (id)layer &&
          NSEqualRects(layer.frame, window.contentView.bounds) && !old_backing.child,
          "renderer follows the replacement content view and leaves the old backing");
    check(window.visible && flushes == flush_calls && removals == removal_calls, "toggle never flushes the renderer");
    printf("{\"case\":\"border_toggle_preserves_content_rect\",\"style_changes\":%u}\n", window.styleChanges);

    NSRect moved = NSOffsetRect(video, -20.5, 1);
    [window setFrame:moved display:NO];
    unsigned changes = window.styleChanges;
    toggle_live_chrome(owner);
    check(window.styleChanges == changes && window.visible && NSEqualRects(window.frame, moved),
          "move without title-bar headroom makes the next toggle a no-op");
    NSRect resized = NSMakeRect(moved.origin.x, moved.origin.y, 90, 200);
    [window setFrame:resized display:NO];
    toggle_live_chrome(owner);
    check(window.styleChanges == changes && window.visible && NSEqualRects(window.frame, resized),
          "resize below the titled minimum makes the next toggle a no-op");
    [window setFrame:video display:NO];
    window.adjustFrame = YES;
    toggle_live_chrome(owner);
    check(window.styleChanges == changes + 1 && window.visible && window_pump_result(owner) == 0 &&
          NSWidth(window.frame) == NSWidth(video) - 1 && NSEqualRects(layer.frame, window.contentView.bounds),
          "a constrained frame uses the returned bounds instead of closing the viewer");
    window.badFrame = YES;
    toggle_live_chrome(owner);
    check(!window.visible && window_pump_result(owner) == -10, "invalid geometry still stops the viewer");
}

@interface UnionTestMenuApplication : NSObject
@property(nonatomic, strong) NSMenu *mainMenu;
@property(weak) id<NSApplicationDelegate> delegate;
@property BOOL throwAfterPublish;
@end
@implementation UnionTestMenuApplication
@synthesize mainMenu = _mainMenu;
- (void)setMainMenu:(NSMenu *)menu {
    _mainMenu = menu;
    if (self.throwAfterPublish) { self.throwAfterPublish = NO; fault(); }
}
@end

static void test_live_menu_lifetime(BOOL titled) {
    destroy_faults = 0;
    UnionTestMenuApplication *app = [UnionTestMenuApplication new];
    NSMenu *previous = (id)[NSObject new];
    app.mainMenu = previous;
    __weak UnionProbeWindow *weak_owner;
    __weak UnionTestChromeWindow *weak_window;
    __weak NSMenu *weak_menu;
    @autoreleasepool {
        UnionProbeWindow *owner = [UnionProbeWindow new];
        owner.stream = YES;
        UnionTestChromeWindow *window = [UnionTestChromeWindow new];
        if (titled) window.styleMask = titled_style;
        window.visible = YES;
        owner.window = (id)window;
        NSMenu *menu = (id)[NSObject new];
        weak_owner = owner; weak_window = window; weak_menu = menu;
        publish_live_menu(owner, (id)app, menu);
        check(app.mainMenu == menu, "only the live viewer's app menu was published");
        unsigned closes = close_calls;
        [owner closeViewer:nil];
        check(close_calls == closes + 1 && window_pump_result(owner) == -2,
              "app-local Close Viewer reaches the existing invisible-window result in either style");
        check(cleanup_window(owner) == 0 && app.mainMenu == previous, "teardown restores its own app menu");
        window.visible = YES;
        closes = close_calls;
        [owner closeViewer:nil];
        check(close_calls == closes && window.visible, "a stale menu action after teardown does nothing");
    }
    check(!weak_owner && !weak_window && !weak_menu, "app menu/window/owner have no retain cycle");
}

static void test_viewer_quit(BOOL minimized) {
    UnionTestMenuApplication *app = [UnionTestMenuApplication new];
    UnionProbeWindow *owner = [UnionProbeWindow new];
    UnionTestChromeWindow *window = [UnionTestChromeWindow new];
    owner.window = (id)window;
    owner.stream = YES;
    owner.display = [UnionDisplay new];
    owner.launched = YES;
    window.visible = !minimized;
    publish_live_menu(owner, (id)app, (id)[NSObject new]);
    if (minimized) [owner.display windowWillMiniaturize:
        [NSNotification notificationWithName:NSWindowWillMiniaturizeNotification object:window]];
    check(window_pump_result(owner) == 0, "minimizing is not a viewer disconnect");
    unsigned closes = close_calls;
    for (int n = 0; n < 2; ++n) {
        check(app.delegate && [app.delegate applicationShouldTerminate:(id)app] == NSTerminateCancel &&
              window_pump_result(owner) == -5 && closes == close_calls,
              "Quit requests the pump's normal disconnect without exiting AppKit or closing reentrantly");
    }
    check(cleanup_window(owner) == 0 && !app.delegate && close_calls == closes + 1,
          "the owner closes once and releases the application delegate");
}

static void test_live_chrome_faults(void) {
    destroy_faults = 0;
    UnionTestMenuApplication *app = [UnionTestMenuApplication new];
    UnionProbeWindow *owner = [UnionProbeWindow new];
    owner.stream = YES;
    UnionTestChromeWindow *window = [UnionTestChromeWindow new];
    owner.window = (id)window;
    NSMenu *previous = (id)[NSObject new];
    NSMenu *menu = (id)[NSObject new];
    app.mainMenu = previous;
    app.throwAfterPublish = YES;
    BOOL threw = NO;
    @try { publish_live_menu(owner, (id)app, menu); }
    @catch (NSException *exception) { (void)exception; threw = YES; }
    check(threw && app.mainMenu == menu, "test induced a partial menu publication");
    check(cleanup_window(owner) == 0 && app.mainMenu == previous, "partial publication can restore the old menu");

    publish_live_menu(owner, (id)app, menu);
    window.title = @"Union — View only";
    window.visible = YES;
    window.throwStyle = YES;
    window.contentView = (id)[UnionTestChromeView new];
    UnionTestScreen *screen = [UnionTestScreen new];
    screen.visibleFrame = NSMakeRect(-100.5, 120.25, 500, 300);
    window.screen = (id)screen;
    [window setFrame:NSMakeRect(5.5, 120.25, 250, 240) display:NO];
    unsigned closes = close_calls, hidden = order_out_calls;
    destroy_faults = CloseFault;
    [owner toggleChrome:nil];
    check(window.styleChanges == 1 && close_calls == closes + 1 && order_out_calls == hidden + 1 &&
          !window.visible && window_pump_result(owner) == -13,
          "partial style mutation and a throwing close retain the native cause");
    destroy_faults = 0;
    app.mainMenu = (id)[NSObject new];
    NSMenu *replacement = app.mainMenu;
    check(cleanup_window(owner) == 0 && app.mainMenu == replacement,
          "cleanup does not clobber app menu state it does not own");
}

@interface UnionTestOwner : UnionProbeWindow
@end
@implementation UnionTestOwner
- (void)dealloc { ++owner_deallocs; }
@end

static void test_enqueue(BOOL throw_enqueue, BOOL throw_status, BOOL ready, BOOL stream, CMTime duration) {
    tracked_format = NULL; tracked_sample = NULL;
    format_creates = format_releases = sample_creates = sample_releases = 0;
    pixel_final_releases = enqueue_calls = 0;
    int32_t result;
    @autoreleasepool {
        UnionProbeWindow *owner = [UnionProbeWindow new];
        UnionTestLayer *layer = [UnionTestLayer new];
        UnionTestRenderer *renderer = [UnionTestRenderer new];
        renderer.throwEnqueue = throw_enqueue; renderer.throwStatus = throw_status; renderer.ready = ready;
        owner.stream = stream;
        CMTime pts = CMTimeMake(7, 200);
        renderer.expectedPTS = pts;
        renderer.expectedDuration = duration;
        layer.renderer = renderer; owner.layer = (id)layer;
        void *bytes = calloc(16 * 16, 4);
        check(bytes != NULL, "allocate owned synthetic pixels");
        CVPixelBufferRef image = NULL;
        CVReturn status = CVPixelBufferCreateWithBytes(kCFAllocatorDefault, 16, 16,
            kCVPixelFormatType_32BGRA, bytes, 16 * 4, release_pixels, NULL, NULL, &image);
        check(status == kCVReturnSuccess && image != NULL, "create real CVPixelBuffer");
        if (!image) { free(bytes); return; }
        uint8_t mode = UINT8_MAX;
        PictureStamp stamp = {7, 12345, DisplayFit};
        check(union_window_enqueue((__bridge void *)owner, image, pts.value, pts.timescale, 0, duration.timescale, stamp, &mode) == -1 &&
              union_window_enqueue((__bridge void *)owner, image, pts.value, pts.timescale, duration.value, 0, stamp, &mode) == -1,
              "reject invalid sample duration before touching the renderer");
        result = union_window_enqueue((__bridge void *)owner, image, pts.value, pts.timescale,
                                      duration.value, duration.timescale, stamp, &mode);
        check(pixel_final_releases == 0, "enqueue never consumes the caller's pixel retain");
        CVPixelBufferRelease(image);
    }
    unsigned expected_creates = ready ? 1 : 0;
    int32_t expected_result = !ready ? 1 : (throw_enqueue || throw_status) ? -4 : 0;
    printf("{\"case\":\"enqueue\",\"throw_enqueue\":%d,\"throw_status\":%d,\"ready\":%d,"
           "\"result\":%d,\"enqueue_calls\":%u,\"format_creates\":%u,\"format_releases\":%u,"
           "\"sample_creates\":%u,\"sample_releases\":%u,\"pixel_final_releases\":%u}\n",
           throw_enqueue, throw_status, ready, result, enqueue_calls, format_creates, format_releases,
           sample_creates, sample_releases, pixel_final_releases);
    check(result == expected_result, "enqueue preserves success/backpressure/exception result");
    check(enqueue_calls == expected_creates, "expected enqueue calls");
    check(format_creates == expected_creates && format_releases == expected_creates, "balanced created format ownership");
    check(sample_creates == expected_creates && sample_releases == expected_creates, "balanced created sample ownership");
    check(pixel_final_releases == 1, "real pixel buffer reached final release after caller release");
    // Avoid leaving intentionally reproduced RED leaks in this isolated process.
    if (tracked_sample && sample_releases == 0) CFRelease(tracked_sample);
    if (tracked_format && format_releases == 0) CFRelease(tracked_format);
}

static void test_destroy(unsigned faults) {
    destroy_faults = faults;
    flush_calls = detach_calls = order_out_calls = close_calls = 0;
    owner_deallocs = layer_deallocs = window_deallocs = renderer_deallocs = 0;
    __weak UnionTestOwner *weak_owner;
    int32_t result;
    @autoreleasepool {
        UnionTestOwner *owner = [UnionTestOwner new];
        UnionTestLayer *layer = [UnionTestLayer new];
        layer.renderer = [UnionTestRenderer new];
        owner.layer = (id)layer;
        owner.window = (id)[UnionTestWindow new];
        weak_owner = owner;
        void *raw = (void *)CFBridgingRetain(owner);
        owner = nil; layer = nil; // Only the transferred bridge owner remains.
        result = union_window_destroy(raw);
    }
    printf("{\"case\":\"destroy\",\"faults\":%u,\"result\":%d,\"flush_calls\":%u,"
           "\"detach_calls\":%u,\"order_out_calls\":%u,\"close_calls\":%u,\"owner_deallocs\":%u,"
           "\"layer_deallocs\":%u,\"window_deallocs\":%u,\"renderer_deallocs\":%u}\n",
           faults, result, flush_calls, detach_calls, order_out_calls, close_calls,
           owner_deallocs, layer_deallocs, window_deallocs, renderer_deallocs);
    check(result == (faults ? -2 : 0), "destroy never reports success after an exception");
    check(flush_calls == 1 && detach_calls == 1 && order_out_calls == 1 && close_calls == 1,
          "every cleanup step attempted despite any previous exception");
    check(weak_owner == nil && owner_deallocs == 1, "transferred owner released exactly once");
    check(layer_deallocs == 1 && window_deallocs == 1 && renderer_deallocs == 1,
          "transferred owner's children released exactly once");
}
static void test_stream_removal(BOOL fail_start, BOOL fail_pending) {
    destroy_faults = fail_start ? FlushFault : 0;
    removal_calls = flush_calls = detach_calls = close_calls = 0;
    owner_deallocs = layer_deallocs = window_deallocs = renderer_deallocs = 0;
    void (^late)(void) = nil;
    __weak UnionTestOwner *weak_owner;
    __weak UnionImageRemoval *weak_removal;
    int32_t first, pending = -99, completed = -99;
    @autoreleasepool {
        UnionTestOwner *owner = [UnionTestOwner new];
        owner.stream = YES;
        UnionTestLayer *layer = [UnionTestLayer new];
        UnionTestRenderer *renderer = [UnionTestRenderer new];
        layer.renderer = renderer; owner.layer = (id)layer;
        owner.window = (id)[UnionTestWindow new];
        weak_owner = owner;
        void *raw = (void *)CFBridgingRetain(owner);
        first = union_window_stream_flush(raw);
        late = renderer.pendingRemoval;
        weak_removal = owner.removal;
        check(late != nil, "renderer took ownership of completion");
        if (!fail_start) {
            renderer.blocked = fail_pending;
            pending = union_window_stream_flush(raw);
            if (!fail_pending && late) {
                late();
                completed = union_window_stream_flush(raw);
            }
        }
        owner = nil; layer = nil; renderer = nil;
        check(union_window_destroy(raw) == 0, "stream window disposes without starting a second flush");
    }
    check(weak_owner == nil && owner_deallocs == 1 && renderer_deallocs == 1 &&
          window_deallocs == 1 && layer_deallocs == 1, "completion cannot keep window or renderer alive");
    check(removal_calls == 1 && flush_calls == 0 && detach_calls == 1 && close_calls == 1,
          "one removal request, no synchronous flush during stream destruction");
    check(first == (fail_start ? -4 : 1), "flush request is not completion; exception is failure");
    check(pending == (fail_start ? -99 : fail_pending ? -3 : 1), "pending flush checks renderer failure");
    check(completed == (fail_start || fail_pending ? -99 : 0), "only completion signals removal");
    BOOL late_after_dispose = late && (fail_start || fail_pending);
    @autoreleasepool {
        check(weak_removal != nil, "the block, not the disposed renderer, owns its completion state");
        if (late_after_dispose) late(); // Owner, layer and renderer are already gone.
    }
    late = nil;
    check(weak_removal == nil, "releasing the completion also releases its state");
    printf("{\"case\":\"stream_removal\",\"fail_start\":%d,\"fail_pending\":%d,"
           "\"first\":%d,\"pending\":%d,\"completed\":%d,\"removal_calls\":%u,\"owner_deallocs\":%u,"
           "\"renderer_deallocs\":%u,\"late_after_dispose\":%d}\n", fail_start, fail_pending,
           first, pending, completed, removal_calls, owner_deallocs, renderer_deallocs,
           late_after_dispose);
}

static void shim_output(void *context, int32_t status, uint32_t flags, void *image,
                        int64_t pts, int32_t scale) {
    check(decoder_stage == 2 && *(unsigned *)context == 0x1234,
          "the live bridge forwarded the callback into the drain context");
    if (shim_interrupted_image) {
        check(status == noErr && flags == (kVTDecodeInfo_Asynchronous | kVTDecodeInfo_FrameInterrupted)
              && image == shim_interrupted_image, "forwarded the SDK interruption without validating its image");
    } else {
        check(status == -9 && flags == kVTDecodeInfo_Asynchronous && !image, "forwarded the callback error");
    }
    check(pts == 89123 && scale == 1000000, "forwarded the callback timestamp");
    ++decoder_callbacks;
}

static void test_decoder_bridge(OSStatus drain_status, BOOL raise) {
    decoder_stage = decoder_callbacks = 0;
    wait_result = drain_status;
    throw_after_drain = raise;
    UnionDecoder *d = calloc(1, sizeof(*d));
    if (!d) { check(NO, "allocate isolated decoder wrapper"); return; }
    OSStatus status = CMVideoFormatDescriptionCreate(kCFAllocatorDefault, kCMVideoCodecType_H264,
        640, 360, NULL, &d->format);
    if (status != noErr) { free(d); check(NO, "create real compressed sample description"); return; }
    // The session is only an owned CF sentinel; no VideoToolbox decoder or AppKit.
    shim_session = CFDataCreate(kCFAllocatorDefault, expected_bytes, sizeof(expected_bytes));
    if (!shim_session) { CFRelease(d->format); free(d); check(NO, "create owned session sentinel"); return; }
    shim_format = d->format;
    shim_decoder = d;
    d->session = (VTDecompressionSessionRef)shim_session;
    if (shim_interrupted_image) { d->width = 640; d->height = 360; }
    unsigned cookie = 0x1234;
    d->context = &cookie; d->output = shim_output;
    uint8_t source[sizeof(expected_bytes)];
    memcpy(source, expected_bytes, sizeof(source));
    status = union_decoder_submit(d, source, sizeof(source), 89123, 33334, 1000000);
    check(status == noErr && shim_sample != NULL, "the shared bridge submitted a real owned sample");
    if (!shim_sample) {
        CFRelease(shim_session); CFRelease(d->format); free(d);
    } else {
        memset(source, 0, sizeof(source));
        int32_t invalidated = 0;
        status = union_decoder_destroy(d, &invalidated);
        check(status == (raise ? -3 : drain_status) && invalidated && decoder_stage == 5 && !shim_sample,
              "terminal path drains, invalidates and releases exactly once, preserving wait failure");
    }
    printf("{\"case\":\"decoder_bridge\",\"interrupted\":%d,\"wait_status\":%d,\"wait_exception\":%d,"
           "\"result\":%d,\"stage\":%u,\"callbacks\":%u}\n",
           shim_interrupted_image != NULL, drain_status, raise, status, decoder_stage, decoder_callbacks);
    shim_session = shim_format = NULL; shim_decoder = NULL;
}

static void test_interrupted_decoder_bridge(void) {
    pixel_final_releases = 0;
    void *pixels = calloc(16 * 16, 4);
    if (!pixels) { check(NO, "allocate isolated interruption pixels"); return; }
    CVReturn status = CVPixelBufferCreateWithBytes(kCFAllocatorDefault, 16, 16,
        kCVPixelFormatType_32BGRA, pixels, 16 * 4, release_pixels, NULL, NULL, &shim_interrupted_image);
    check(status == kCVReturnSuccess && shim_interrupted_image, "create real interrupted callback image");
    if (!shim_interrupted_image) { free(pixels); return; }
    test_decoder_bridge(noErr, NO);
    check(pixel_final_releases == 0, "callback did not consume the borrowed image");
    CVPixelBufferRelease(shim_interrupted_image);
    shim_interrupted_image = NULL;
    check(pixel_final_releases == 1, "interrupted image reached final release after its owner's release");
    printf("{\"case\":\"interrupted_image_ownership\",\"pixel_final_releases\":%u}\n", pixel_final_releases);
}

// AppKit-shaped doubles only. The peek queue holds labels and the pump queue
// holds NSObject doubles. Nothing is posted to AppKit or the WindowServer.
@interface FocusTestApp : NSObject
@property(getter=isActive) BOOL active;
@property(strong) NSWindow *keyWindow;
@property(copy) NSArray<NSString *> *pending;
@property(copy) void (^duringPeek)(void);
@property unsigned peeks;
@property(copy) NSArray *pumpEvents;
@property(strong) NSMutableArray *sent;
@property(weak) UnionFocusProbe *pumpOwner;
@property(weak) UnionProbeWindow *viewerOwner;
@property unsigned dequeues, updates;
@property BOOL dispatchSawVeto;
@property(copy) void (^duringSend)(NSEvent *);
- (NSEvent *)nextEventMatchingMask:(NSEventMask)mask untilDate:(NSDate *)date
                           inMode:(NSRunLoopMode)mode dequeue:(BOOL)dequeue;
@end
@implementation FocusTestApp
- (NSEvent *)nextEventMatchingMask:(NSEventMask)mask untilDate:(NSDate *)date
                           inMode:(NSRunLoopMode)mode dequeue:(BOOL)dequeue {
    check(mask == NSEventMaskAny && [date isEqual:NSDate.distantPast] && [mode isEqual:NSDefaultRunLoopMode],
          "event lookup is nonwaiting and uses any event in default mode");
    check(_viewerOwner || dequeue == (_pumpOwner != nil), "only the pump removes events; no extra pump peek");
    if (dequeue) {
        unsigned i = _dequeues++;
        return i < _pumpEvents.count ? _pumpEvents[i] : nil;
    }
    ++_peeks;
    if (_duringPeek) _duringPeek();
    return (id)_pending.firstObject;
}
- (void)updateWindows { ++_updates; }
- (void)sendEvent:(NSEvent *)event {
    check((_pumpOwner || _viewerOwner) && _sent && event, "send only to the armed application double");
    _dispatchSawVeto = _pumpOwner.lost && _pumpOwner.disarmed && !_pumpOwner.prior;
    [_sent addObject:event];
    if (_duringSend) _duringSend(event);
}
@end

@interface FocusTestCenter : NSObject
@property(copy) void (^duringRemove)(void);
@property unsigned removals;
@end
@implementation FocusTestCenter
- (void)removeObserver:(id)token {
    check(token != nil, "deregister the exact workspace token");
    ++_removals;
    if (_duringRemove) _duringRemove();
}
@end

@interface FocusTestWorkspace : NSObject
@property(strong) NSRunningApplication *frontmostApplication;
@property(strong) FocusTestCenter *notificationCenter;
@end
@implementation FocusTestWorkspace
@end

@interface FocusTestRunningApp : NSObject
@property NSApplicationActivationPolicy activationPolicy;
@property(getter=isTerminated) BOOL terminated;
@property(getter=isHidden) BOOL hidden;
@property unsigned activations;
@end
@implementation FocusTestRunningApp
- (BOOL)activateFromApplication:(NSRunningApplication *)source options:(NSApplicationActivationOptions)options {
    check(source && source != (id)self && options == 0, "use cooperative activation, never forcing options");
    ++_activations;
    return YES;
}
@end

@interface FocusTestWindow : UnionTestWindow
@property(nonatomic, getter=isKeyWindow) BOOL keyWindow;
@property(getter=isVisible) BOOL visible;
@property(copy) NSString *title;
@property(strong) NSView *contentView;
@property NSRect contentLayoutRect;
@property NSWindowOcclusionState occlusionState;
@property(weak) id delegate;
@property unsigned keyDipsRemaining, keyDipsObserved;
@end
@implementation FocusTestWindow
@synthesize keyWindow = _keyWindow;
- (BOOL)isKeyWindow {
    if (!_keyDipsRemaining) return _keyWindow;
    --_keyDipsRemaining;
    ++_keyDipsObserved;
    return NO;
}
@end

@interface FocusTestPainting : NSObject
@property unsigned paints;
@property(copy) void (^onPaint)(void);
@property(copy) void (^onColor)(CGColorRef);
- (void)setBackgroundColor:(CGColorRef)color;
@end
@implementation FocusTestPainting
- (void)setBackgroundColor:(CGColorRef)color {
    ++_paints;
    if (_onColor) _onColor(color);
    if (_onPaint) _onPaint();
}
@end

@interface FocusTestContent : NSObject
@property(strong) FocusTestPainting *layer;
@property(weak) UnionFocusProbe *probe;
@property(weak) NSWindow *window;
@property NSRect frame, bounds, visibleRect;
@property(getter=isFlipped) BOOL flipped;
@property(copy) void (^onDispose)(void);
@end
@implementation FocusTestContent
- (void)dealloc { if (_onDispose) _onDispose(); }
- (NSPoint)convertPoint:(NSPoint)point fromView:(NSView *)view {
    check(view == nil, "convert the event from window coordinates");
    return NSMakePoint(point.x - 5, point.y - 10);
}
@end

@interface FocusTestProbe : UnionFocusProbe
@property BOOL inside;
@property NSUInteger buttons;
@property BOOL moveLayoutOnSnapshot;
@property(copy) void (^duringSnapshot)(void);
@property(copy) void (^duringTerminalRead)(void);
@property unsigned insideReads;
@property BOOL firstInsideReadOutside;
@property(copy) void (^nextInsideRead)(void);
@property BOOL reenterOnce;
@property unsigned reentries;
@property unsigned outsideReads;
@end
@implementation FocusTestProbe
- (BOOL)pointerInside {
    ++_insideReads;
    if (_nextInsideRead) {
        _nextInsideRead();
        self.nextInsideRead = nil;
    }
    if (_reenterOnce) {
        _reenterOnce = NO;
        ++_reentries;
        return YES;
    }
    if (_insideReads == 1 && _firstInsideReadOutside) {
        ++_outsideReads;
        return NO;
    }
    if (_insideReads == 3) {
        // After the ordinary dispatch and focus check, during focus_snapshot.
        if (_moveLayoutOnSnapshot) ((FocusTestContent *)self.content).visibleRect = NSMakeRect(0, 0, 10, 10);
        if (_duringSnapshot) _duringSnapshot();
    }
    if (_insideReads == 4 && _duringTerminalRead) _duringTerminalRead();
    return self.inside;
}
- (NSUInteger)pressedMouseButtons { return self.buttons; }
@end

static FocusTestProbe *focus_test_probe(BOOL exited) {
    FocusTestProbe *p = [FocusTestProbe new];
    FocusTestApp *app = [FocusTestApp new];
    FocusTestWindow *window = [FocusTestWindow new];
    FocusTestWorkspace *workspace = [FocusTestWorkspace new];
    FocusTestContent *content = [FocusTestContent new];
    p.stream = YES;
    p.app = (id)app;
    p.window = (id)window;
    p.workspace = (id)workspace;
    p.current = (id)[FocusTestRunningApp new];
    p.prior = (id)[FocusTestRunningApp new];
    p.content = (id)content;
    content.layer = [FocusTestPainting new];
    content.probe = p;
    content.window = p.window;
    content.frame = window.contentLayoutRect = NSMakeRect(0, 0, 100, 100);
    content.bounds = NSMakeRect(-5, -10, 100, 100);
    content.visibleRect = NSMakeRect(0, 0, 80, 80);
    window.contentView = p.content;
    workspace.frontmostApplication = p.current;
    workspace.notificationCenter = [FocusTestCenter new];
    p.workspaceObserver = [NSObject new];
    p.transitions = [UnionFocusTransitions new];
    p.stage = FocusConfirmed;
    p.exited = exited;
    p.inside = !exited;
    app.active = YES;
    app.keyWindow = p.window;
    window.visible = window.keyWindow = YES;
    window.occlusionState = NSWindowOcclusionStateVisible;
    return p;
}

@interface FocusTestEvent : NSObject
@property(nonatomic) NSTimeInterval timestamp;
@property(nonatomic) NSEventType type;
@property(strong) NSWindow *window;
@property NSEventModifierFlags flags;
@property unsigned short physicalKey;
@property BOOL repeat, keyboardReadable;
@property unsigned typeReads, positionReads, keyReads, modifierReads;
@property BOOL shiftFlagsReadable, shiftFlagsThrow;
@property NSPoint position;
@property BOOL positionReadable, positionThrows;
@property(copy) void (^firstTypeRead)(void);
@end
@implementation FocusTestEvent
@synthesize type = _type;
- (NSEventType)type {
    if (++_typeReads == 1 && _firstTypeRead) _firstTypeRead();
    return _type;
}
- (NSPoint)locationInWindow {
    ++_positionReads;
    check(_positionReadable && _type == NSEventTypeMouseMoved, "only eligible owned movement reads position");
    if (_positionThrows) fault();
    return _position;
}
- (unsigned short)keyCode {
    ++_keyReads;
    check(_keyboardReadable && (_type == NSEventTypeKeyDown || _type == NSEventTypeKeyUp ||
                                _type == NSEventTypeFlagsChanged),
          "read key code only on an owned eligible event type");
    return _physicalKey;
}
- (NSEventModifierFlags)modifierFlags {
    ++_modifierReads;
    check(_keyboardReadable && ((_type == NSEventTypeKeyDown && !_repeat) ||
          (_type == NSEventTypeFlagsChanged && _shiftFlagsReadable)), "read only designated chord or left side bits");
    if (_shiftFlagsThrow) fault();
    return _flags;
}
- (BOOL)isARepeat {
    check(_keyboardReadable && _type == NSEventTypeKeyDown, "read repeat only on an owned down");
    return _repeat;
}
@end

static const NSEventModifierFlags test_pause_chord = NSEventModifierFlagControl | NSEventModifierFlagOption;

static FocusTestEvent *focus_test_event(NSWindow *window, NSEventType type, NSEventModifierFlags flags, BOOL repeat) {
    FocusTestEvent *event = [FocusTestEvent new];
    event.window = window;
    event.type = type;
    event.flags = flags;
    event.repeat = repeat;
    // Independent fixture literal: the physical Escape value in HIToolbox Events.h.
    event.physicalKey = 0x35;
    event.keyboardReadable = YES;
    return event;
}

static uint32_t focus_test_pump(FocusTestProbe *p, BOOL escapeEnabled, NSArray *events, NSArray *sent) {
    FocusTestApp *app = (id)p.app;
    app.pumpOwner = p;
    app.pumpEvents = events;
    app.sent = [NSMutableArray array];
    app.dequeues = app.updates = app.peeks = 0;
    app.dispatchSawVeto = NO;
    focus_runloop_turns = focus_transaction_flushes = 0;
    focus_pump_application = p.app;
    uint32_t flags = 0;
    uint64_t epoch = 0;
    void *owner = (__bridge void *)p;
    int32_t result = escapeEnabled ? union_focus_window_pump_b5(owner, &flags, &epoch) :
        union_focus_window_pump(owner, &flags, &epoch);
    focus_pump_application = nil;
    app.pumpOwner = nil;
    check(result == 0, "production pump returns a current observation");
    check(app.dequeues == events.count + 1 && app.peeks == 0, "one lookup per event and a final empty lookup, no peek");
    check(app.updates == 1 && focus_runloop_turns == 1 && focus_transaction_flushes == 1,
          "pump uses just the legacy servicing calls");
    check([app.sent isEqualToArray:sent], "only expected ordinary events reach sendEvent, in queue order");
    return flags;
}

static void test_focus_local_escape(void) {
    // FocusConfirmed is local ownership only, including while acquire is pending.
    for (unsigned localConfirmed = 0; localConfirmed <= 1; ++localConfirmed) {
        FocusTestProbe *p = focus_test_probe(!localConfirmed);
        p.stage = localConfirmed ? FocusConfirmed : FocusRequested;
        FocusTestApp *app = (id)p.app;
        FocusTestEvent *down = focus_test_event(p.window, NSEventTypeKeyDown,
            test_pause_chord | NSEventModifierFlagShift | NSEventModifierFlagCapsLock | 1UL, NO);
        FocusTestEvent *ordinary = focus_test_event(p.window, NSEventTypeMouseMoved, 0, NO);
        ordinary.keyboardReadable = NO;
        uint32_t flags = focus_test_pump(p, YES, @[down, ordinary], @[ordinary]);
        check(p.lost && p.disarmed && !p.prior && (flags & 16U), "reserved down publishes sticky loss and clears prior");
        check(app.dispatchSawVeto, "native veto already applied before the next ordinary dispatch");
        check(down.typeReads == 1, "reserved down never reaches ordinary focus classification before the veto");

        FocusTestEvent *repeat = focus_test_event(p.window, NSEventTypeKeyDown, 0, YES);
        FocusTestEvent *foreignUp = focus_test_event((id)[FocusTestWindow new], NSEventTypeKeyUp, 0, NO);
        foreignUp.keyboardReadable = NO;
        FocusTestEvent *otherUp = focus_test_event(p.window, NSEventTypeKeyUp, 0, NO);
        otherUp.physicalKey = 0;
        FocusTestEvent *up = focus_test_event(p.window, NSEventTypeKeyUp, 0, NO);
        flags = focus_test_pump(p, YES, @[repeat, foreignUp, otherUp, up], @[foreignUp, otherUp]);
        check(p.lost && p.disarmed && !p.prior && (flags & 16U), "paired up never clears or re-arms the veto");
        focus_test_pump(p, YES, @[up, repeat], @[up, repeat]);
        printf("{\"case\":\"focus_local_escape\",\"local_focus_confirmed\":%u}\n", localConfirmed);
    }
}

static void test_focus_local_escape_ineligible(void) {
    for (unsigned scenario = 0; scenario < 11; ++scenario) {
        FocusTestProbe *p = focus_test_probe(NO);
        p.stage = FocusIdle; // Independently observe the special veto, not ordinary B4 conflict.
        FocusTestApp *app = (id)p.app;
        FocusTestEvent *event = focus_test_event(p.window, NSEventTypeKeyDown, test_pause_chord, NO);
        switch (scenario) {
            case 0: event.window = (id)[FocusTestWindow new]; break;
            case 1: event.window = nil; break;
            case 2: app.active = NO; break;
            case 3: app.keyWindow = (id)[FocusTestWindow new]; break;
            case 4: ((FocusTestWindow *)p.window).keyWindow = NO; break;
            case 5: event.type = NSEventTypeFlagsChanged; break;
            case 6: event.flags = NSEventModifierFlagControl; break;
            case 7: event.flags = NSEventModifierFlagOption; break;
            case 8: event.type = NSEventTypeKeyUp; break;
            case 9: event.repeat = YES; break;
            case 10: event.physicalKey = 0; break; // Ctrl+Option on another physical key
        }
        event.keyboardReadable = scenario > 5;
        NSRunningApplication *prior = p.prior;
        uint32_t flags = focus_test_pump(p, YES, @[event], @[event]);
        check(!p.lost && !p.disarmed && p.prior == prior && !(flags & 16U), "ineligible event never starts a local pause");
    }
    printf("{\"case\":\"focus_local_escape_ineligible\",\"passed_through_cases\":11}\n");
}

static void test_focus_local_escape_pairing(void) {
    for (unsigned change = 0; change < 3; ++change) {
        FocusTestProbe *p = focus_test_probe(NO);
        FocusTestEvent *down = focus_test_event(p.window, NSEventTypeKeyDown, test_pause_chord, NO);
        FocusTestEvent *repeat = focus_test_event(p.window, NSEventTypeKeyDown, test_pause_chord, YES);
        FocusTestEvent *up = focus_test_event(p.window, NSEventTypeKeyUp, 0, NO);
        focus_test_pump(p, YES, @[down], @[]);
        switch (change) {
            case 0: [p appWillResign:nil]; break;
            case 1: [p windowDidResignKey:[NSNotification notificationWithName:NSWindowDidResignKeyNotification
                                                                       object:p.window]]; break;
            case 2: {
                // A fresh unmodified press cannot inherit a missed key-up.
                FocusTestEvent *fresh = focus_test_event(p.window, NSEventTypeKeyDown, 0, NO);
                focus_test_pump(p, YES, @[fresh], @[fresh]);
                break;
            }
        }
        uint32_t flags = focus_test_pump(p, YES, @[repeat, up], @[repeat, up]);
        check(p.lost && p.disarmed && !p.prior && (flags & 16U), "only the pairing ends, never the veto");
    }
    printf("{\"case\":\"focus_local_escape_pairing\",\"abandoned_pair_cases\":3}\n");
}

static void test_focus_local_escape_legacy(void) {
    FocusTestProbe *legacy = focus_test_probe(NO);
    FocusTestEvent *down = focus_test_event(legacy.window, NSEventTypeKeyDown, test_pause_chord, NO);
    down.keyboardReadable = NO;
    uint32_t flags = focus_test_pump(legacy, NO, @[down], @[down]);
    check(legacy.lost && !legacy.disarmed && (flags & 16U), "legacy chord is dispatched and only a normal conflict");

    FocusTestProbe *ordinary = focus_test_probe(NO);
    FocusTestEvent *scroll = focus_test_event(ordinary.window, NSEventTypeScrollWheel, 0, NO);
    scroll.keyboardReadable = NO;
    flags = focus_test_pump(ordinary, YES, @[scroll], @[scroll]);
    check(ordinary.lost && !ordinary.disarmed && (flags & 16U), "B5 ordinary events still run focus_event and sendEvent");
    printf("{\"case\":\"focus_local_escape_legacy_and_ordinary\"}\n");
}

static FocusTestEvent *focus_test_motion(FocusTestProbe *p, NSPoint point) {
    FocusTestEvent *event = focus_test_event(p.window, NSEventTypeMouseMoved, 0, NO);
    event.position = point;
    event.positionReadable = YES;
    return event;
}

typedef struct {
    uint32_t flags;
    uint64_t epoch;
    UnionFocusMotion motion;
} FocusTestMotionTick;

static FocusTestMotionTick focus_test_motion_tick(FocusTestProbe *p, uint64_t expectedEpoch,
        NSArray *events, NSArray *sent, int32_t expectedStatus) {
    FocusTestApp *app = (id)p.app;
    app.pumpOwner = p;
    app.pumpEvents = events;
    app.sent = [NSMutableArray array];
    app.peeks = app.dequeues = 0;
    focus_pump_application = p.app;
    uint32_t flags = UINT32_MAX;
    uint64_t epoch = UINT64_MAX;
    UnionFocusMotion sample = { 1, 2, 3, 4, 5, 6, 1, 1 };
    int32_t status = union_focus_window_pump_b5_motion((__bridge void *)p, &flags, &epoch,
                                                      expectedEpoch, &sample);
    focus_pump_application = nil;
    app.pumpOwner = nil;
    check(status == expectedStatus, "opt-in pump reports the expected status");
    if (status != 0) check(flags == 0 && epoch == 0, "motion error does not publish a stale observation");
    check([app.sent isEqualToArray:sent], "motion pump preserves ordinary dispatch order");
    check(app.dequeues <= 32 && app.peeks == 0, "motion adds no lookup and keeps the 32-event limit");
    if (!sample.present) {
        check(sample.x == 0 && sample.y == 0 && sample.width == 0 && sample.height == 0 &&
              sample.boundsX == 0 && sample.boundsY == 0 && !sample.flipped,
              "absence clears all out fields");
    } else {
        check(status == 0 && flags == 7 && epoch == expectedEpoch,
              "present sample agrees with the final focus observation");
    }
    return (FocusTestMotionTick){ flags, epoch, sample };
}

static UnionFocusMotion focus_test_motion_pump(FocusTestProbe *p, uint64_t expectedEpoch,
        NSArray *events, NSArray *sent, int32_t expectedStatus) {
    return focus_test_motion_tick(p, expectedEpoch, events, sent, expectedStatus).motion;
}

static void test_focus_motion_admission(void) {
    FocusTestProbe *p = focus_test_probe(NO);
    ((FocusTestContent *)p.content).flipped = YES;
    FocusTestEvent *first = focus_test_motion(p, NSMakePoint(20, 30));
    FocusTestEvent *last = focus_test_motion(p, NSMakePoint(40, 50));
    FocusTestEvent *foreign = focus_test_event((id)[FocusTestWindow new], NSEventTypeMouseMoved, 0, NO);
    FocusTestEvent *ordinary = focus_test_event(p.window, NSEventTypeFlagsChanged, 0, NO);
    NSArray *events = @[foreign, first, ordinary, last];
    if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
    UnionFocusMotion motion = focus_test_motion_pump(p, 1, events, events, 0);
    check(foreign.positionReads == 0 && ordinary.positionReads == 0,
          "foreign and ordinary events never read their position");
    check(first.positionReads == 1 && last.positionReads == 1 && motion.present == 1 &&
          motion.x == 35 && motion.y == 40 && motion.boundsX == -5 && motion.boundsY == -10 &&
          motion.width == 100 && motion.height == 100 && motion.flipped == 1,
          "latest owned movement yields one content-local candidate");
    FocusTestMotionTick idle = focus_test_motion_tick(p, 1, @[], @[], 0);
    check(!idle.motion.present && idle.flags == 7 && idle.epoch == 1, "a later idle pump cannot replay motion");

    FocusTestEvent *disabled = focus_test_event(p.window, NSEventTypeMouseMoved, 0, NO);
    check(focus_test_pump(p, NO, @[disabled], @[disabled]) == 7 && disabled.typeReads == 1,
          "B4 uses its exact original event path");
    check(focus_test_pump(p, YES, @[disabled], @[disabled]) == 7 && disabled.typeReads == 3 &&
          disabled.positionReads == 0, "pause-only still does not read motion");
    printf("{\"case\":\"focus_motion_admission\"}\n");
}

static void test_focus_motion_unarmed(void) {
    for (unsigned kind = 0; kind < 6; ++kind) {
        FocusTestProbe *p = focus_test_probe(NO);
        FocusTestEvent *event = focus_test_event(p.window, NSEventTypeMouseMoved, 0, NO);
        FocusTestWindow *window = (id)p.window;
        switch (kind) {
            case 0: p.stage = FocusClickDown; p.buttons = 1; break;
            case 1: ((FocusTestApp *)p.app).active = NO; break;
            case 2: window.keyWindow = NO; break;
            case 3: break; // caller supplies the wrong observer epoch
            case 4: window.contentView = (id)[FocusTestContent new]; break;
            case 5: ((FocusTestContent *)p.content).bounds = NSMakeRect(-1e100, 0, 100, 100); break;
        }
        FocusTestMotionTick tick = focus_test_motion_tick(p, kind == 3 ? 1 : 0, @[event], @[event], 0);
        check(!tick.motion.present &&
              event.positionReads == 0, "unconfirmed, stale or ambiguous input reads no position");
        if (kind >= 3) check(tick.flags == 7 && tick.epoch == 0, "unarmed geometry or epoch leaves the actual observation intact");
    }
    FocusTestProbe *p = focus_test_probe(NO);
    ((FocusTestWindow *)p.window).contentLayoutRect = NSMakeRect(10, 0, 90, 100);
    for (unsigned kind = 0; kind < 3; ++kind) {
        FocusTestEvent *valid = focus_test_motion(p, NSMakePoint(20, 30));
        FocusTestEvent *invalid = focus_test_motion(p, kind == 0 ? NSMakePoint(88, 30) :
                                                   kind == 1 ? NSMakePoint(8, 30) : NSMakePoint(NAN, 30));
        NSArray *events = @[valid, invalid];
        check(!focus_test_motion_pump(p, 0, events, events, 0).present,
              "clipped, chrome or invalid latest motion does not replay the older point");
    }
    printf("{\"case\":\"focus_motion_unarmed\"}\n");
}

static void test_focus_motion_revoked(void) {
    for (unsigned kind = 0; kind < 10; ++kind) {
        FocusTestProbe *p = focus_test_probe(NO);
        FocusTestApp *app = (id)p.app;
        FocusTestEvent *move = focus_test_motion(p, NSMakePoint(20, 30));
        FocusTestEvent *pause = focus_test_event(p.window, NSEventTypeKeyDown, test_pause_chord, NO);
        FocusTestEvent *ordinary = focus_test_event(p.window, NSEventTypeFlagsChanged, 0, NO);
        __weak FocusTestProbe *weakProbe = p;
        if (kind) app.duringSend = ^(NSEvent *event) {
            if (event != (id)ordinary) return;
            FocusTestProbe *p = weakProbe;
            switch (kind) {
                case 1: ((FocusTestApp *)p.app).keyWindow = nil; break;
                case 2:
                    if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
                    break;
                case 3: ((FocusTestContent *)p.content).bounds = NSMakeRect(-5, -10, 110, 100); break;
                case 4: p.exited = YES; p.inside = NO; break;
                case 5: p.disarmed = YES; break;
                case 6: p.closed = YES; break;
                case 7: p.drag = YES; break;
                case 8: fault(); break;
                case 9: break; // exceed the bounded drain budget
            }
        };
        NSMutableArray *events = [NSMutableArray arrayWithArray:@[move, kind ? ordinary : pause]];
        if (kind == 9) while (events.count < 32) [events addObject:ordinary];
        NSArray *sent = kind ? events : @[move];
        check(!focus_test_motion_pump(p, 0, events, sent, kind == 8 ? -2 : 0).present &&
              move.positionReads == 1, "same-tick pause, veto, layout change, exception or cap discards staged motion");
        app.duringSend = nil;
    }
    printf("{\"case\":\"focus_motion_revoked\"}\n");
}

static void test_focus_motion_final_fence(void) {
    FocusTestProbe *p = focus_test_probe(NO);
    p.moveLayoutOnSnapshot = YES;
    FocusTestEvent *move = focus_test_motion(p, NSMakePoint(20, 30));
    if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
    FocusTestMotionTick tick = focus_test_motion_tick(p, 1, @[move], @[move], 0);
    check(!tick.motion.present && move.positionReads == 1 && tick.flags == 7 && tick.epoch == 1,
          "post-pump layout change at final observation discards staged motion");
    p = focus_test_probe(NO);
    move.window = p.window;
    move.positionThrows = YES;
    check(!focus_test_motion_pump(p, 0, @[move], @[move], -2).present,
          "a throwing position read still dispatches the ordinary event and publishes no motion");
    check(p.lost, "an uncertain observation cannot leave a restorable handoff");
    printf("{\"case\":\"focus_motion_final_fence\"}\n");
}

static void test_focus_motion_terminal_veto(void) {
    for (unsigned kind = 0; kind < 4; ++kind) {
        FocusTestProbe *p = focus_test_probe(NO);
        UnionFocusTransitions *mailbox = p.transitions;
        if (focus_observer_enter(mailbox)) focus_observer_finish(mailbox, NO);
        p.duringSnapshot = ^{ focus_test_snapshot_gate = &mailbox->gate; };
        __block unsigned vetoes = 0;
        __block BOOL held = NO;
        focus_test_after_snapshot = ^{
            ++vetoes;
            held = focus_observer_enter(mailbox);
            if (held && kind != 2) { focus_observer_finish(mailbox, kind == 1); held = NO; }
        };
        FocusTestEvent *move = focus_test_motion(p, NSMakePoint(20, 30));
        NSArray *events = kind == 3 ? @[] : @[move];
        FocusTestMotionTick tick = focus_test_motion_tick(p, 1, events, events, 0);
        focus_test_snapshot_gate = NULL;
        focus_test_after_snapshot = nil;
        if (held) focus_observer_finish(mailbox, NO);
        check(vetoes == 1 && move.positionReads == (kind == 3 ? 0U : 1U), "late observer ran after the initial snapshot, once");
        check(!tick.motion.present && (tick.flags & 16U) && tick.epoch == 0,
              "late observer invalidation publishes loss and clears the old epoch even without a point");
        printf("{\"case\":\"focus_motion_terminal_veto\",\"kind\":%u,\"vetoes\":%u,\"flags\":%u,\"epoch\":%llu,\"present\":%u}\n",
               kind, vetoes, tick.flags, (unsigned long long)tick.epoch, tick.motion.present);
    }
}

@interface FocusTestPoolToken : NSObject
@property(copy) void (^onDispose)(void);
@end
@implementation FocusTestPoolToken
- (void)dealloc { if (_onDispose) _onDispose(); }
@end

static void focus_test_schedule_pool_disposal(void (^callback)(void)) {
    FocusTestPoolToken *token = [FocusTestPoolToken new];
    token.onDispose = callback;
    // ARC emits a real autorelease into the production pump's current pool.
    __autoreleasing FocusTestPoolToken *deferred = token;
    (void)deferred;
}

static void test_focus_motion_pump_drain(void) {
    for (unsigned kind = 0; kind < 5; ++kind) {
        FocusTestProbe *p = focus_test_probe(NO);
        FocusTestApp *app = (id)p.app;
        if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
        __weak FocusTestProbe *weak = p;
        __block unsigned disposals = 0;
        app.duringSend = ^(NSEvent *event) {
            (void)event;
            focus_test_schedule_pool_disposal(^{
                FocusTestProbe *p = weak;
                ++disposals;
                check(p.insideReads >= 3, "actual pump pool drains after its initial snapshot");
                switch (kind) {
                    case 0: p.lost = YES; break;
                    case 1: if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO); break;
                    case 2: ((FocusTestContent *)p.content).visibleRect = NSMakeRect(0, 0, 10, 10); break;
                    case 3: ((FocusTestApp *)p.app).keyWindow = nil; break;
                    case 4: p.windowFailure = WindowPumpFailed; break;
                }
            });
        };
        FocusTestEvent *move = focus_test_motion(p, NSMakePoint(20, 30));
        FocusTestMotionTick tick = focus_test_motion_tick(p, 1, @[move], @[move], kind == 4 ? -2 : 0);
        check(disposals == 1 && move.positionReads == 1, "pump-pool disposal ran exactly once for a staged point");
        check(!tick.motion.present, "pump-pool disposal prevents publication of the staged point");
        if (kind == 2) check(tick.flags == 7 && tick.epoch == 1, "drain layout-only drop does not revoke the episode");
        else if (kind != 4) check((tick.flags & 16U) && tick.epoch == 0, "drain ownership veto publishes loss and clears the epoch");
        printf("{\"case\":\"focus_motion_pump_drain\",\"kind\":%u,\"disposals\":%u,\"flags\":%u,\"epoch\":%llu,\"present\":%u}\n",
               kind, disposals, tick.flags, (unsigned long long)tick.epoch, tick.motion.present);
    }
}

static void test_focus_motion_terminal_cleanup(void) {
    for (unsigned kind = 0; kind < 2; ++kind) {
        FocusTestProbe *p;
        @autoreleasepool { p = focus_test_probe(NO); }
        FocusTestApp *app = (id)p.app;
        if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
        __weak FocusTestProbe *weak = p;
        __block unsigned disposals = 0;
        void (^revoke)(void) = ^{
            FocusTestProbe *p = weak;
            ++disposals;
            if (p && focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
        };
        if (kind == 0) {
            p.duringTerminalRead = ^{ focus_test_schedule_pool_disposal(revoke); };
        } else {
            // Same geometry, different view. Leaving the original view's last
            // ARC release after the observer stamp would hide this revocation.
            @autoreleasepool { ((FocusTestContent *)p.content).onDispose = revoke; }
            app.duringSend = ^(NSEvent *event) {
                (void)event;
                focus_test_schedule_pool_disposal(^{
                    FocusTestProbe *p = weak;
                    FocusTestContent *view = [FocusTestContent new];
                    view.window = p.window;
                    view.frame = p.content.frame;
                    view.bounds = p.content.bounds;
                    view.visibleRect = p.content.visibleRect;
                    p.window.contentView = p.content = (id)view;
                });
            };
        }
        FocusTestEvent *move = focus_test_motion(p, NSMakePoint(20, 30));
        FocusTestMotionTick tick = focus_test_motion_tick(p, 1, @[move], @[move], 0);
        check(disposals == 1 && move.positionReads == 1 && !tick.motion.present && (tick.flags & 16U) && tick.epoch == 0,
              "terminal read-pool or bound-view ARC cleanup precedes the final mailbox fence");
        printf("{\"case\":\"focus_motion_terminal_cleanup\",\"kind\":%u,\"disposals\":%u,\"flags\":%u,\"epoch\":%llu,\"present\":%u}\n",
               kind, disposals, tick.flags, (unsigned long long)tick.epoch, tick.motion.present);
    }
}

static void test_focus_motion_prior_veto(void) {
    for (unsigned kind = 0; kind < 2; ++kind) {
        FocusTestProbe *p = focus_test_probe(NO);
        FocusTestApp *app = (id)p.app;
        if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
        FocusTestEvent *move = focus_test_motion(p, NSMakePoint(20, 30));
        FocusTestEvent *layout = focus_test_event(p.window, NSEventTypeFlagsChanged, 0, NO);
        FocusTestEvent *lose = focus_test_event(p.window, NSEventTypeFlagsChanged, 0, NO);
        FocusTestEvent *resume = focus_test_event(p.window, NSEventTypeFlagsChanged, 0, NO);
        __weak FocusTestProbe *weak = p;
        app.duringSend = ^(NSEvent *event) {
            FocusTestProbe *p = weak;
            if (kind && event == (id)layout) ((FocusTestContent *)p.content).visibleRect = NSMakeRect(0, 0, 10, 10);
            if (event == (id)lose || event == (id)resume) ((FocusTestApp *)p.app).active = event == (id)resume;
        };
        NSArray *events = @[move, layout, lose, resume];
        FocusTestMotionTick tick = focus_test_motion_tick(p, 1, events, events, 0);
        check(app.active && move.positionReads == 1 && !tick.motion.present && (tick.flags & 16U) && tick.epoch == 0,
              "same-tick ownership veto survives recovery, including after layout alone dropped the point");
        printf("{\"case\":\"focus_motion_prior_veto\",\"kind\":%u,\"flags\":%u,\"epoch\":%llu}\n",
               kind, tick.flags, (unsigned long long)tick.epoch);
    }
}

static void test_focus_motion_clean_leave(void) {
    FocusTestProbe *p = focus_test_probe(NO);
    FocusTestApp *app = (id)p.app;
    if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
    FocusTestEvent *move = focus_test_motion(p, NSMakePoint(20, 30));
    FocusTestEvent *leave = focus_test_event(p.window, NSEventTypeMouseExited, 0, NO);
    __weak FocusTestProbe *weak = p;
    app.duringSend = ^(NSEvent *event) {
        if (event != (id)leave) return;
        FocusTestProbe *owner = weak;
        owner.exited = YES;
        owner.inside = NO;
    };
    NSArray *events = @[move, leave];
    FocusTestMotionTick tick = focus_test_motion_tick(p, 1, events, events, 0);
    check(move.positionReads == 1 && !tick.motion.present, "clean leave discards staged motion");
    check(tick.flags == 13U && tick.epoch == 1 && p.prior, "clean leave remains eligible for ordered focus handoff");
    check(NSApp == nil, "clean leave double does not initialize NSApplication");
    printf("{\"case\":\"focus_motion_clean_leave\",\"flags\":%u,\"epoch\":%llu,\"present\":%u}\n",
           tick.flags, (unsigned long long)tick.epoch, tick.motion.present);
}

static void test_focus_motion_leave_veto(BOOL unarmed) {
    enum { PumpLoss, TerminalLoss, TerminalAdvance, Reenter, CleanLeave, PumpOwnerLoss, PumpAdvance };
    const struct { unsigned kind; BOOL usableLayout; const char *name; } noPoint[] = {
        {CleanLeave, YES, "stale caller preserves clean leave"},
        {PumpOwnerLoss, YES, "unarmed leave reports completed key-window loss at the pump drain"},
        {PumpAdvance, YES, "unarmed leave reports observer advance at the pump drain"},
        {TerminalLoss, YES, "unarmed leave reports late recorded loss at the terminal drain"},
        {TerminalAdvance, YES, "unarmed leave reports late observer advance at the terminal drain"},
        {CleanLeave, NO, "unusable layout preserves clean leave"},
        {TerminalAdvance, NO, "unusable layout does not hide late observer advance"},
    };
    for (unsigned i = 0; i < (unarmed ? sizeof(noPoint) / sizeof(*noPoint) : Reenter + 1U); ++i) {
        const unsigned kind = unarmed ? noPoint[i].kind : i;
        FocusTestProbe *p = focus_test_probe(NO);
        FocusTestApp *app = (id)p.app;
        NSRunningApplication *prior = p.prior;
        if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
        const BOOL staleCaller = unarmed && noPoint[i].usableLayout;
        if (unarmed && !noPoint[i].usableLayout) p.window.contentView = (id)[FocusTestContent new];
        FocusTestEvent *move = focus_test_motion(p, NSMakePoint(20, 30));
        FocusTestEvent *leave = focus_test_event(p.window, NSEventTypeMouseExited, 0, NO);
        FocusTestEvent *reenter = focus_test_event(p.window, NSEventTypeMouseEntered, 0, NO);
        __weak FocusTestProbe *weak = p;
        __block unsigned disposals = 0;
        void (^revoke)(void) = ^{
            FocusTestProbe *owner = weak;
            ++disposals;
            check(owner.exited && !owner.inside && !owner.lost && owner.insideReads >= 3,
                  "cleanup invalidates an already observed clean leave");
            if (kind == TerminalAdvance || kind == PumpAdvance) {
                BOOL entered = focus_observer_enter(owner.transitions);
                check(entered, "admit the synthetic same-app transition");
                if (entered) focus_observer_finish(owner.transitions, NO);
            } else if (kind == PumpOwnerLoss) {
                // Ownership is gone when the terminal read begins, without an observer notification.
                ((FocusTestApp *)owner.app).keyWindow = nil;
            } else if (unarmed) {
                [owner appWillResign:nil]; // Record loss after the terminal ownership read.
            } else {
                owner.lost = YES;
            }
        };
        app.duringSend = ^(NSEvent *event) {
            FocusTestProbe *owner = weak;
            if (event == (id)leave) {
                owner.exited = YES;
                owner.inside = NO;
                if (kind == PumpLoss || kind == PumpOwnerLoss || kind == PumpAdvance)
                    focus_test_schedule_pool_disposal(revoke);
                if (kind == TerminalLoss || kind == TerminalAdvance)
                    focus_test_schedule_pool_disposal(^{
                        weak.nextInsideRead = ^{ focus_test_schedule_pool_disposal(revoke); };
                    });
            } else if (event == (id)reenter) {
                owner.inside = YES;
            }
        };
        NSArray *events = kind == Reenter ? @[move, leave, reenter] : @[move, leave];
        FocusTestMotionTick tick = focus_test_motion_tick(p, staleCaller ? 0 : 1, events, events, 0);
        if (unarmed) {
            const BOOL clean = kind == CleanLeave;
            const BOOL advanced = kind == TerminalAdvance || kind == PumpAdvance;
            UnionFocusStamp stamp;
            check(focus_transition_stamp(p.transitions, &stamp) && stamp.epoch == (advanced ? 2U : 1U) &&
                  stamp.foreign == 0, "synthetic mailbox advances only in its selected cleanup case");
            check(disposals == (clean ? 0U : 1U) && move.positionReads == 0 && !tick.motion.present,
                  "no point is read or published, and the selected cleanup runs exactly once");
            if (kind == TerminalLoss) check(p.lost, "resignation double recorded a loss");
            if (kind == PumpOwnerLoss) check(!app.keyWindow, "key ownership double completed the loss");
            check(clean ? tick.flags == 13U && tick.epoch == 1 && p.prior == prior :
                  (tick.flags & 24U) == 24U && tick.epoch == 0 && (kind != PumpOwnerLoss || !(tick.flags & 4U)),
                  noPoint[i].name);
            printf("{\"case\":\"focus_motion_unarmed_leave\",\"variant\":\"%s\",\"expected_epoch\":%u,\"disposals\":%u,"
                   "\"position_reads\":%u,\"flags\":%u,\"epoch\":%llu,\"present\":%u,\"prior_retained\":%d}\n",
                   noPoint[i].name, staleCaller ? 0U : 1U, disposals, move.positionReads, tick.flags,
                   (unsigned long long)tick.epoch, tick.motion.present, p.prior == prior);
            continue;
        }
        check(disposals == (kind == Reenter ? 0U : 1U) && move.positionReads == 1,
              "leave veto follows a staged point and exactly the intended cleanup or reentry");
        check(!tick.motion.present && tick.flags == (kind == Reenter ? 31U : 29U) && tick.epoch == 0,
              "cleanup loss, observer advance, or reentry takes precedence over leave");
        printf("{\"case\":\"focus_motion_leave_veto\",\"kind\":%u,\"disposals\":%u,\"flags\":%u,\"epoch\":%llu,\"present\":%u}\n",
               kind, disposals, tick.flags, (unsigned long long)tick.epoch, tick.motion.present);
    }
}

static void test_focus_click_observed_crossing(void) {
    for (unsigned armed = 0; armed < 2; ++armed) {
        FocusTestProbe *p = focus_test_probe(NO);
        if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
        p.firstInsideReadOutside = YES;
        FocusTestEvent *move = focus_test_motion(p, NSMakePoint(20, 30));
        FocusTestMotionTick tick = focus_test_motion_tick(p, armed, @[move], @[move], 0);
        check(p.outsideReads == 1 && p.insideReads >= 4 && p.inside && !p.exited && NSApp == nil,
              "first post-dispatch sample observes a crossing without a tracking exit; later reads recover");
        check(move.positionReads == armed, "only the armed click tick stages a point");
        check(!tick.motion.present && (tick.flags & 16U) && tick.epoch == 0,
              "observed crossing vetoes click authority with or without a point");
        printf("{\"case\":\"focus_click_observed_crossing\",\"armed\":%u,\"outside_reads\":%u,"
               "\"flags\":%u,\"epoch\":%llu,\"present\":%u}\n", armed, p.outsideReads,
               tick.flags, (unsigned long long)tick.epoch, tick.motion.present);
    }
}

static void test_focus_click_admission(void) {
    // Same callbacks as the split review: a temporary loss seen only by the
    // pause classifier and a clip change in a real terminal-pool disposal.
    for (unsigned kind = 1; kind <= 4; ++kind) {
        const BOOL mutatesLayout = kind == 2 || kind == 4;
        FocusTestProbe *p = focus_test_probe(NO);
        FocusTestWindow *window = (id)p.window;
        if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
        FocusTestEvent *move = focus_test_motion(p, NSMakePoint(20, 30));
        NSArray *events = @[move];
        __weak FocusTestProbe *owner = p;
        __block unsigned layoutDisposals = 0;
        if (mutatesLayout) {
            p.duringTerminalRead = ^{
                focus_test_schedule_pool_disposal(^{
                    ++layoutDisposals;
                    FocusTestProbe *p = owner;
                    if (kind == 2) {
                        ((FocusTestContent *)p.content).visibleRect = NSMakeRect(0, 0, 10, 10);
                    } else {
                        // Equal rectangles do not license a point from a different view.
                        FocusTestContent *view = [FocusTestContent new];
                        view.window = p.window;
                        view.frame = p.content.frame;
                        view.bounds = p.content.bounds;
                        view.visibleRect = p.content.visibleRect;
                        p.window.contentView = p.content = (id)view;
                    }
                });
            };
        } else {
            FocusTestEvent *up = focus_test_event(p.window, NSEventTypeKeyUp, 0, NO);
            if (kind == 3) up.physicalKey = 0; // Ordinary non-Escape key-up.
            __weak FocusTestWindow *weakWindow = window;
            up.firstTypeRead = ^{ weakWindow.keyDipsRemaining = 1; };
            events = @[move, up];
        }
        const uint64_t expectedEpoch = kind == 3 ? 0 : 1;
        FocusTestMotionTick tick = focus_test_motion_tick(p, expectedEpoch, events, events, 0);
        check(move.positionReads == (kind == 3 ? 0U : 1U) && NSApp == nil, "samples only an armed owned move");
        check(window.keyDipsObserved == (mutatesLayout ? 0U : 1U) && window.keyWindow,
              "classifier-only loss is witnessed once and later ownership matches");
        check(layoutDisposals == (mutatesLayout ? 1U : 0U), "exact terminal pool disposal witnessed");
        if (mutatesLayout) {
            check(!tick.motion.present && tick.flags == 7U && tick.epoch == 1,
                  "terminal-drain clip or content replacement drops point without revocation");
        } else {
            check(!tick.motion.present && (tick.flags & 16U) && tick.epoch == 0 && !p.disarmed,
                  "pause classifier owner-loss vetoes focus with or without a point, without consuming the key");
            FocusTestMotionTick next = focus_test_motion_tick(p, 1, @[], @[], 0);
            check((next.flags & 16U) && !next.epoch, "later matching ownership cannot clear the recorded loss");
        }
        printf("{\"case\":\"focus_click_admission\",\"kind\":%u,\"expected_epoch\":%llu,\"flags\":%u,"
               "\"epoch\":%llu,\"present\":%u,\"transient_owner_reads\":%u,\"layout_disposals\":%u}\n",
               kind, (unsigned long long)expectedEpoch, tick.flags, (unsigned long long)tick.epoch,
               tick.motion.present, window.keyDipsObserved, layoutDisposals);
    }

    FocusTestProbe *hover = focus_test_probe(NO);
    hover.hover = YES;
    FocusTestApp *app = (id)hover.app;
    FocusTestEvent *move = focus_test_motion(hover, NSMakePoint(20, 30));
    focus_runloop_turns = focus_transaction_flushes = 0;
    focus_test_motion_tick(hover, 0, @[move], @[], -1);
    check(!app.dequeues && !app.updates && !focus_runloop_turns && !focus_transaction_flushes &&
          !hover.insideReads && !move.typeReads && !move.positionReads, "hover mode rejects before servicing or dispatch");
    printf("{\"case\":\"focus_click_hover_rejected\",\"dequeues\":%u}\n", app.dequeues);

    FocusTestProbe *p = focus_test_probe(NO);
    __weak FocusTestProbe *owner = p;
    p.duringTerminalRead = ^{
        focus_test_schedule_pool_disposal(^{
            [owner windowWillClose:[NSNotification notificationWithName:NSWindowWillCloseNotification object:owner.window]];
        });
    };
    move = focus_test_motion(p, NSMakePoint(20, 30));
    FocusTestEvent *pause = focus_test_event(p.window, NSEventTypeKeyDown, test_pause_chord, NO);
    FocusTestMotionTick tick = focus_test_motion_tick(p, 0, @[move, pause], @[move], 0);
    check(move.positionReads == 1 && p.closed && p.disarmed && !p.prior &&
          (tick.flags & (16U | 64U)) == (16U | 64U) && !(tick.flags & 4U) && !tick.epoch && !tick.motion.present,
          "close and reserved pause both survive cleanup and prevent a point");
    printf("{\"case\":\"focus_click_close_pause\",\"flags\":%u}\n", tick.flags);
    test_focus_click_observed_crossing();
}

// Independent device masks and physical positions from IOLLEvent.h/Events.h.
static const NSEventModifierFlags test_left_shift_bit = 0x2, test_right_shift_bit = 0x4;

static FocusTestEvent *focus_test_shift(NSWindow *window, NSEventModifierFlags flags) {
    FocusTestEvent *event = focus_test_event(window, NSEventTypeFlagsChanged, flags, NO);
    event.physicalKey = 0x38;
    event.shiftFlagsReadable = YES;
    return event;
}

typedef struct {
    uint32_t flags, edge;
    uint64_t epoch;
} FocusTestShiftTick;

static FocusTestShiftTick focus_test_shift_tick(FocusTestProbe *p, uint64_t expectedEpoch,
        NSArray *events, NSArray *sent, int32_t expectedStatus) {
    FocusTestApp *app = (id)p.app;
    app.pumpOwner = p;
    app.pumpEvents = events;
    app.sent = [NSMutableArray array];
    app.dequeues = app.peeks = app.updates = 0;
    focus_runloop_turns = focus_transaction_flushes = 0;
    focus_pump_application = p.app;
    FocusTestShiftTick tick = { UINT32_MAX, UINT32_MAX, UINT64_MAX };
    const int32_t status = union_focus_window_pump_b5_shift((__bridge void *)p, &tick.flags,
                                                          &tick.epoch, expectedEpoch, &tick.edge);
    focus_pump_application = nil;
    app.pumpOwner = nil;
    check(status == expectedStatus, "Shift pump reports the expected status");
    if (expectedStatus != 0)
        check(tick.flags == 0 && tick.edge == 0 && tick.epoch == 0, "Shift error clears every output");
    check([app.sent isEqualToArray:sent], "Shift pump preserves non-Escape dispatch order");
    const unsigned budget = expectedStatus == -1 ? 0 : (unsigned)MIN(events.count + 1, 32U);
    check((app.dequeues == budget || (p.closed && app.dequeues == sent.count && app.dequeues <= budget)) &&
          !app.peeks && app.updates <= 1 &&
          focus_runloop_turns == app.updates && focus_transaction_flushes == app.updates,
          "Shift uses the existing pump only, with no peek and the same cap");
    return tick;
}

static void test_focus_shift_admission(void) {
    FocusTestProbe *p = focus_test_probe(NO);
    if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
    const NSEventModifierFlags aggregate = NSEventModifierFlagShift;
    const NSEventModifierFlags masks[] = { aggregate | test_left_shift_bit, 0,
        aggregate | test_left_shift_bit | test_right_shift_bit, aggregate | test_right_shift_bit };
    for (unsigned i = 0; i < 4; ++i) {
        p.insideReads = 0;
        FocusTestEvent *edge = focus_test_shift(p.window, masks[i]);
        FocusTestShiftTick tick = focus_test_shift_tick(p, 1, @[edge], @[edge], 0);
        const uint32_t expected = i % 2 == 0 ? 1U : 2U;
        check(tick.flags == 7 && tick.epoch == 1 && tick.edge == expected &&
              edge.keyReads == 1 && edge.modifierReads == 1 && !edge.positionReads,
              "own Left Shift edge comes from its side bit, including while Right Shift is held");
        printf("{\"case\":\"focus_shift_admission\",\"kind\":%u,\"flags\":%u,\"epoch\":%llu,\"edge\":%u,\"key_reads\":%u,\"modifier_reads\":%u}\n",
               i, tick.flags, (unsigned long long)tick.epoch, tick.edge, edge.keyReads, edge.modifierReads);
    }
    p.insideReads = 0;
    FocusTestShiftTick idle = focus_test_shift_tick(p, 1, @[], @[], 0);
    check(idle.flags == 7 && idle.epoch == 1 && idle.edge == 0, "idle tick cannot replay an edge");
}

static void test_focus_shift_read_boundary(void) {
    for (unsigned i = 0; i < 7; ++i) {
        FocusTestProbe *p = focus_test_probe(NO);
        FocusTestEvent *event = focus_test_shift(p.window, NSEventModifierFlagShift | test_right_shift_bit);
        event.keyboardReadable = i == 1;
        event.shiftFlagsReadable = NO;
        switch (i) {
            case 0: event.window = (id)[FocusTestWindow new]; break;
            case 1: event.physicalKey = 0x3c; break;
            case 2: p.hover = YES; break;
            default: break;
        }
        if (i >= 4) {
            if (i == 6) focus_test_motion_tick(p, 0, @[event], @[event], 0);
            else check(focus_test_pump(p, i == 5, @[event], @[event]) == 7, "existing mode still pumps normally");
        } else {
            FocusTestShiftTick tick = focus_test_shift_tick(p, i == 3 ? 1 : 0,
                @[event], i == 2 ? @[] : @[event], i == 2 ? -1 : 0);
            check(tick.flags == (i == 2 ? 0U : 7U) && tick.epoch == 0 && !tick.edge,
                  "foreign, right-only, hover and stale requests never publish a Left Shift edge");
            if (i == 2) check(!event.typeReads && !((FocusTestApp *)p.app).updates,
                             "hover rejects before event service");
        }
        check(event.keyReads == (i == 1 ? 1U : 0U) && !event.modifierReads,
              "only armed, own-window flagsChanged reads the physical position; right does not read flags");
    }
    printf("{\"case\":\"focus_shift_read_boundary\"}\n");
}

static void test_focus_shift_vetoes(void) {
    enum { Overflow, AggregateOnly, SideOnly, PauseAfter, PauseBefore, Cap, Leave, Reenter, Drag,
           TransientOwnerLoss, NoEdgeOwnerLoss, SampleException, Close };
    for (unsigned i = Overflow; i <= Close; ++i) {
        FocusTestProbe *p = focus_test_probe(NO);
        FocusTestApp *app = (id)p.app;
        if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
        NSWindow *window = p.window;
        FocusTestEvent *down = focus_test_shift(window, NSEventModifierFlagShift | test_left_shift_bit);
        FocusTestEvent *up = focus_test_shift(window, 0);
        FocusTestEvent *pause = focus_test_event(window, NSEventTypeKeyDown, test_pause_chord, NO);
        FocusTestEvent *ordinary = focus_test_event(window, NSEventTypeMouseMoved, 0, NO);
        FocusTestEvent *leave = focus_test_event(window, NSEventTypeMouseExited, 0, NO);
        FocusTestEvent *reenter = focus_test_event(window, NSEventTypeMouseEntered, 0, NO);
        FocusTestEvent *drag = focus_test_event(window, NSEventTypeLeftMouseDragged, 0, NO);
        NSArray *events = @[down], *sent = events;
        switch (i) {
            case Overflow: events = sent = @[down, up]; break;
            case AggregateOnly: down.flags = NSEventModifierFlagShift; break;
            case SideOnly: down.flags = test_left_shift_bit; break;
            case PauseAfter: events = @[down, pause]; break;
            case PauseBefore: events = @[pause, down]; break;
            case Cap: {
                NSMutableArray *many = [NSMutableArray arrayWithObject:down];
                for (unsigned j = 1; j < 33; ++j) [many addObject:ordinary];
                events = many;
                sent = [many subarrayWithRange:NSMakeRange(0, 32)];
                break;
            }
            case Leave: events = sent = @[down, leave, up]; break;
            case Reenter: events = sent = @[down, leave, reenter, up]; break;
            case Drag: events = sent = @[down, drag, up]; break;
            case TransientOwnerLoss: events = sent = @[down, ordinary, up]; break;
            case NoEdgeOwnerLoss: events = sent = @[ordinary, ordinary]; break;
            case SampleException: down.shiftFlagsThrow = YES; break;
            case Close: events = @[down, ordinary]; break;
        }
        if (i == PauseBefore) down.keyboardReadable = NO;
        if (i == Leave || i == Reenter || i == Drag || i == TransientOwnerLoss) up.keyboardReadable = NO;
        __weak FocusTestProbe *weak = p;
        __block unsigned ordinaryDispatched = 0;
        app.duringSend = ^(NSEvent *event) {
            FocusTestProbe *owner = weak;
            FocusTestApp *app = (id)owner.app;
            if (event == (id)leave) {
                owner.inside = NO;
                owner.exited = YES; // Model the owned tracking-area dispatch.
            } else if (event == (id)reenter) {
                owner.inside = YES;
                owner.lost = owner.exited;
            } else if (event == (id)ordinary) {
                ++ordinaryDispatched;
                if (i == TransientOwnerLoss || i == NoEdgeOwnerLoss) {
                    app.active = i == TransientOwnerLoss || ordinaryDispatched == 2;
                }
            } else if (event == (id)down) {
                if (i == TransientOwnerLoss) app.active = NO;
                if (i == Close) [owner windowWillClose:
                    [NSNotification notificationWithName:NSWindowWillCloseNotification object:window]];
            }
        };
        FocusTestShiftTick tick = focus_test_shift_tick(p, 1, events, sent, i == SampleException ? -2 : 0);
        check(!tick.edge && down.modifierReads == ((i == PauseBefore || i == NoEdgeOwnerLoss) ? 0U : 1U),
              "veto drops the eligible edge, and Escape or observed loss prevents subsequent field reads");
        if (i == Leave) check(tick.flags == 13 && tick.epoch == 1, "clean leave is preserved without an edge");
        else if (i != SampleException) {
            const uint32_t bit = i == Close ? 64U : i == Drag ? 32U : 16U;
            check((tick.flags & bit) && !tick.epoch, "key tick returns the fresh lifecycle veto");
        }
        if (i == Overflow) check(up.modifierReads == 1 && p.lost, "two ordered edges retire the episode; never coalesce");
        if (i == PauseBefore || i == PauseAfter)
            check(p.disarmed && !p.prior && pause.keyReads == 1 && pause.modifierReads == 1 &&
                  (i == PauseAfter || app.dispatchSawVeto), "existing local Escape is consumed and latched before dispatch");
        if (i == NoEdgeOwnerLoss || i == TransientOwnerLoss)
            check(app.active && ordinaryDispatched > 0, "later restored ownership cannot erase the observed drop");
        if (i == Cap) check(app.dequeues == 32 && app.sent.count == 32, "cap discards a previously staged edge");
        printf("{\"case\":\"focus_shift_vetoes\",\"kind\":%u,\"flags\":%u,\"epoch\":%llu,\"edge\":%u}\n",
               i, tick.flags, (unsigned long long)tick.epoch, tick.edge);
    }
}

static void test_focus_shift_pool_fence(void) {
    for (unsigned i = 0; i < 5; ++i) {
        FocusTestProbe *p = focus_test_probe(NO);
        FocusTestApp *app = (id)p.app;
        if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
        FocusTestEvent *down = focus_test_shift(p.window, NSEventModifierFlagShift | test_left_shift_bit);
        __weak FocusTestProbe *owner = p;
        __block unsigned disposals = 0;
        void (^disposal)(void) = ^{
            FocusTestProbe *p = owner;
            ++disposals;
            switch (i) {
                case 0: ((FocusTestApp *)p.app).keyWindow = nil; break;
                case 1: case 4:
                    if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
                    break;
                case 2: {
                    FocusTestWindow *replacement = [FocusTestWindow new];
                    replacement.visible = replacement.keyWindow = YES;
                    replacement.occlusionState = NSWindowOcclusionStateVisible;
                    ((FocusTestApp *)p.app).keyWindow = p.window = (id)replacement;
                    break;
                }
                case 3: ((FocusTestApp *)p.app).active = NO; break;
            }
        };
        if (i < 2) app.duringSend = ^(NSEvent *event) {
            (void)event;
            focus_test_schedule_pool_disposal(disposal);
        };
        else p.duringTerminalRead = ^{ focus_test_schedule_pool_disposal(disposal); };
        // Also check a stale, unarmed turn still reports the late observer veto.
        FocusTestShiftTick tick = focus_test_shift_tick(p, i == 4 ? 0 : 1, @[down], @[down], 0);
        check(disposals == 1 && down.modifierReads == (i == 4 ? 0U : 1U) &&
              !tick.edge && (tick.flags & 16U) && !tick.epoch,
              "both real pool drains precede exact window/lifecycle publication even with no sample");
        printf("{\"case\":\"focus_shift_pool_fence\",\"kind\":%u,\"disposals\":%u,\"flags\":%u,\"epoch\":%llu,\"edge\":%u}\n",
               i, disposals, tick.flags, (unsigned long long)tick.epoch, tick.edge);
    }
}

static void focus_shift_tests(void) {
    test_focus_shift_admission();
    test_focus_shift_read_boundary();
    test_focus_shift_vetoes();
    test_focus_shift_pool_fence();
    check(NSApp == nil, "Shift doubles did not initialize NSApplication");
}

static void focus_pointer_motion_tests(void) {
    test_focus_click_admission();
    test_focus_motion_admission();
    test_focus_motion_unarmed();
    test_focus_motion_revoked();
    test_focus_motion_final_fence();
    test_focus_motion_terminal_veto();
    test_focus_motion_pump_drain();
    test_focus_motion_terminal_cleanup();
    test_focus_motion_prior_veto();
    test_focus_motion_clean_leave();
    test_focus_motion_leave_veto(NO);
    test_focus_motion_leave_veto(YES);
    check(NSApp == nil, "motion doubles did not initialize NSApplication");
}

static void focus_local_escape_tests(void) {
    test_focus_local_escape();
    test_focus_local_escape_ineligible();
    test_focus_local_escape_pairing();
    test_focus_local_escape_legacy();
    check(NSApp == nil, "escape pump doubles did not initialize NSApplication");
}

static bool focus_test_timely(const void *fresh) { return *(const bool *)fresh; }
static uint64_t focus_test_snapshot(FocusTestProbe *p, uint32_t expected) {
    uint32_t flags;
    uint64_t epoch;
    focus_check(p);
    focus_snapshot(p, &flags, &epoch);
    check(flags == expected, "the exact pre-control native snapshot is eligible");
    return epoch;
}

static void test_focus_sticky_exit(void) {
    enum { Clean, FirstRead, BetweenEvents, PumpDrain, TerminalDrain, KeyLoss, Episode, Buttons };
    for (unsigned motion = 0; motion <= 1; ++motion) {
        for (unsigned kind = Clean; kind <= Buttons; ++kind) {
            FocusTestProbe *p = focus_test_probe(NO);
            p.hover = !motion;
            FocusTestApp *app = (id)p.app;
            FocusTestRunningApp *prior = (id)p.prior;
            if (focus_observer_enter(p.transitions)) focus_observer_finish(p.transitions, NO);
            FocusTestEvent *move = focus_test_motion(p, NSMakePoint(20, 30));
            FocusTestEvent *leave = focus_test_event(p.window, NSEventTypeMouseExited, 0, NO);
            FocusTestEvent *later = focus_test_event(p.window, NSEventTypeFlagsChanged, 0, NO);
            __weak FocusTestProbe *weak = p;
            __block unsigned drains = 0;
            app.duringSend = ^(NSEvent *event) {
                FocusTestProbe *owner = weak;
                if (event == (id)later) owner.inside = NO;
                if (event != (id)leave) return;
                owner.exited = YES;
                owner.inside = kind == BetweenEvents;
                owner.reenterOnce = kind == FirstRead;
                focus_test_schedule_pool_disposal(^{
                    FocusTestProbe *owner = weak;
                    ++drains;
                    check(!owner.inside, "the final dispatch has already returned outside");
                    if (kind == PumpDrain) owner.reenterOnce = YES;
                    if (kind < TerminalDrain) return;
                    // Schedule from the first read *after* the event pool drains.
                    owner.nextInsideRead = ^{
                        focus_test_schedule_pool_disposal(^{
                            FocusTestProbe *owner = weak;
                            ++drains;
                            if (kind == TerminalDrain) owner.reenterOnce = YES;
                            if (kind == KeyLoss) ((FocusTestApp *)owner.app).keyWindow = nil;
                            if (kind == Episode && focus_observer_enter(owner.transitions))
                                focus_observer_finish(owner.transitions, NO);
                            if (kind == Buttons) owner.buttons = 1;
                        });
                    };
                });
            };
            NSArray *events = kind == BetweenEvents ? @[move, leave, later] : @[move, leave];
            uint32_t flags;
            if (motion) {
                FocusTestMotionTick tick = focus_test_motion_tick(p, 1, events, events, 0);
                flags = tick.flags;
                check(!tick.motion.present && move.positionReads == 1 && tick.epoch == (kind == Clean),
                      "exit retires motion; only a clean leave preserves the observer epoch");
            } else {
                flags = focus_test_pump(p, YES, events, events);
                check(!move.positionReads, "B5 hover never samples motion");
            }
            check(drains == (kind >= TerminalDrain ? 2U : 1U) && !p.inside &&
                  p.reentries == (kind == FirstRead || kind == PumpDrain || kind == TerminalDrain),
                  "the intended dispatch or pool boundary witnessed a transient reentry");
            check(kind == Clean ? flags == 13U : (flags & (16U | 32U)) != 0,
                  "observed reentry, ownership, episode or button veto supersedes a clean leave");
            app.keyWindow = p.window;
            p.buttons = 0;
            bool fresh = true;
            const int32_t result = union_focus_window_return((__bridge void *)p, kind == Episode ? 2 : 1,
                                                            focus_test_timely, &fresh);
            check(result == (kind == Clean) && prior.activations == (kind == Clean),
                  "later matching samples cannot restore a vetoed handoff");
            printf("{\"case\":\"focus_sticky_exit\",\"motion\":%u,\"kind\":%u,\"flags\":%u,\"drains\":%u}\n",
                   motion, kind, flags, drains);
        }
    }
}

static void test_focus_queued_reentry(void) {
    for (unsigned veto = 0; veto <= 5; ++veto) {
        FocusTestProbe *p = focus_test_probe(YES);
        FocusTestApp *app = (id)p.app;
        FocusTestRunningApp *prior = (id)p.prior;
        // The last scheduler sample is clean; a second exit means the new
        // pointer sample is also clean, despite the pending re-entry history.
        uint64_t epoch = focus_test_snapshot(p, 1 | 4 | 8);
        check(!p.lost && !p.pointerInside, "ordinary exit was observed with the pointer outside");
        if (veto == 1) app.pending = @[@"re-entry", @"second exit"];
        __weak FocusTestProbe *weak = p;
        bool fresh = true;
        bool *clock = &fresh;
        app.duringPeek = ^{
            if (veto == 2) [weak windowWillClose:
                [NSNotification notificationWithName:NSWindowWillCloseNotification object:weak.window]];
            if (veto == 3) weak.buttons = 1;
            if (veto == 4) prior.terminated = YES;
            if (veto == 5) *clock = false;
        };
        NSArray *pending = app.pending;
        int32_t result = union_focus_window_return((__bridge void *)p, epoch, focus_test_timely, &fresh);
        check(result == (veto ? 0 : 1) && prior.activations == (veto ? 0U : 1U),
              "pending re-entry and post-peek close, drag, prior loss and expiry veto return");
        check(app.pending == pending && app.peeks == 1, "effect leaves the entire pending queue in order");
        check(p.prior == nil && !p.pointerInside, "return attempt consumes the prior and does not change the pointer");
        app.duringPeek = nil;
        printf("{\"case\":\"focus_return\",\"veto\":%u,\"result\":%d,\"activations\":%u}\n",
               veto, result, prior.activations);
    }
}

static NSNotification *focus_foreign_note(void) {
    return [NSNotification notificationWithName:NSWorkspaceDidActivateApplicationNotification object:nil
        userInfo:@{NSWorkspaceApplicationKey: [FocusTestRunningApp new]}];
}

static void test_focus_green_epoch(void) {
    // ACK boundary codes: admitted, observer twice, queue, ownership twice.
    const int32_t expected[] = {1, 5, 5, 4, 3, 3};
    for (unsigned veto = 0; veto <= 5; ++veto) {
        FocusTestProbe *p = focus_test_probe(NO);
        FocusTestPainting *layer = (id)p.content.layer;
        FocusTestApp *app = (id)p.app;
        // Owner snapshot before the Rust control poll and matched ACK/host grant.
        uint64_t epoch = focus_test_snapshot(p, 1 | 2 | 4);
        check(!p.lost && focus_owns(p), "earlier snapshot was green-eligible");
        void (^transition)(NSNotification *) = focus_workspace_callback(p.transitions, p.current);
        if (veto == 1) transition(focus_foreign_note());
        check(focus_owns(p), "a current coordinate/window snapshot alone misses transition history");
        if (veto == 2) app.duringPeek = ^{ transition(focus_foreign_note()); };
        if (veto == 3) app.pending = @[@"app-local close"];
        if (veto == 4) {
            __weak FocusTestWindow *window = (id)p.window;
            app.duringPeek = ^{ window.keyWindow = NO; };
        }
        if (veto == 5) p.lost = YES;
        bool fresh = true;
        check(union_focus_window_show((__bridge void *)p, 3) == -1, "unconditional green is unavailable");
        int32_t result = union_focus_window_confirm_ack((__bridge void *)p, epoch, focus_test_timely, &fresh);
        check(result == expected[veto], "green reports the rejecting ownership, event or observer check");
        check(layer.paints == (veto ? 0U : 1U),
              "foreign epoch, pending event or exact key loss after the ACK snapshot never publishes green");
        check((p.window.title != nil) == !veto, "refusal does not publish an acknowledged title");
        printf("{\"case\":\"focus_green\",\"veto\":%u,\"result\":%d,\"paints\":%u}\n",
               veto, result, layer.paints);
    }
}

static bool focus_test_before_cutoff(const void *context) {
    FocusTestClock *clock = (FocusTestClock *)context;
    ++clock->reads;
    clock->sampled = clock->now;
    clock->sampledOutsideGate = os_unfair_lock_trylock(clock->gate);
    if (clock->sampledOutsideGate) os_unfair_lock_unlock(clock->gate);
    return clock->sampled < clock->cutoff;
}

static void test_focus_final_cutoff(BOOL returning) {
    const unsigned cutoff = 100;
    for (unsigned resumeAt = cutoff - 1; resumeAt <= cutoff + 1; ++resumeAt) {
        FocusTestProbe *p = focus_test_probe(returning);
        FocusTestApp *app = (id)p.app;
        FocusTestPainting *layer = (id)p.content.layer;
        FocusTestRunningApp *prior = (id)p.prior;
        app.pending = @[];
        NSArray *pending = app.pending;
        uint64_t epoch = focus_test_snapshot(p, 1 | 4 | (returning ? 8 : 2));
        UnionFocusTransitions *mailbox = p.transitions;
        uint64_t foreign = p.atGesture;
        FocusTestClock clock = {.gate = &mailbox->gate, .now = cutoff - 2,
                                .cutoff = cutoff, .resumeAt = resumeAt};
        focus_snapshot_clock = &clock;
        int32_t result = returning
            ? union_focus_window_return((__bridge void *)p, epoch, focus_test_before_cutoff, &clock)
            : union_focus_window_confirm_ack((__bridge void *)p, epoch, focus_test_before_cutoff, &clock);
        focus_snapshot_clock = NULL;

        UnionFocusStamp stamp;
        check(clock.snapshotUnlocks == 1 && clock.beforeResume == cutoff - 2 && clock.now == resumeAt &&
              focus_transition_stamp(mailbox, &stamp) && stamp.epoch == epoch && stamp.foreign == foreign,
              "one successful final mailbox snapshot spans the clock advance with no transition");
        check(clock.reads == 1 && clock.sampledOutsideGate, "the deadline callback runs once outside the mailbox lock");
        check(focus_owns(p) && app.peeks == 1 && app.pending == pending && pending.count == 0,
              "the deadline fixture leaves exact ownership and the empty queue unchanged");
        BOOL allowed = resumeAt < cutoff;
        BOOL paint = allowed && !returning;
        check(result == (allowed ? 1 : returning ? 0 : 6),
              "green reports deadline expiry without changing the return status");
        check(layer.paints == (unsigned)paint &&
              prior.activations == (unsigned)(allowed && returning) && (p.window.title != nil) == paint &&
              p.lost == !allowed && p.prior == (paint ? (id)prior : nil),
              returning ? "focus return honors the cutoff after the mailbox snapshot"
                        : "green paint honors the cutoff after the mailbox snapshot");
        printf("{\"case\":\"focus_final_cutoff\",\"returning\":%d,\"cutoff\":%u,\"before_snapshot_return\":%u,"
               "\"at_snapshot_return\":%u,\"sampled\":%u,\"snapshot_unlocks\":%u,\"outside_lock\":%d,"
               "\"result\":%d,\"paints\":%u,\"activations\":%u}\n",
               returning, cutoff, clock.beforeResume, resumeAt, clock.sampled, clock.snapshotUnlocks,
               clock.sampledOutsideGate, result, layer.paints, prior.activations);
    }
}

@interface FocusTestNote : NSObject
@property(copy) NSDictionary * (^readInfo)(void);
@property unsigned reads;
@end
@implementation FocusTestNote
- (NSDictionary *)userInfo {
    ++_reads;
    return _readInfo ? _readInfo() : nil;
}
@end

static void test_focus_observer_drain(void) {
    const int64_t test_limit = 2 * NSEC_PER_SEC;
    dispatch_semaphore_t entered = dispatch_semaphore_create(0);
    dispatch_semaphore_t release = dispatch_semaphore_create(0);
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    FocusTestNote *held = [FocusTestNote new];
    held.readInfo = ^{
        dispatch_semaphore_signal(entered);
        if (dispatch_semaphore_wait(release, dispatch_time(DISPATCH_TIME_NOW, test_limit)) != 0)
            return (NSDictionary *)nil;
        return focus_foreign_note().userInfo;
    };
    FocusTestNote *lateNote = [FocusTestNote new];
    __weak FocusTestProbe *weakOwner = nil;
    __weak UnionFocusTransitions *weakMailbox = nil;
    void (^late)(NSNotification *) = nil;
    @autoreleasepool {
        FocusTestProbe *p = focus_test_probe(NO);
        weakOwner = p;
        weakMailbox = p.transitions;
        late = focus_workspace_callback(p.transitions, p.current);
        FocusTestWorkspace *workspace = (id)p.workspace;
        FocusTestCenter *center = workspace.notificationCenter;
        void (^copied)(NSNotification *) = late;
        center.duringRemove = ^{ copied((id)lateNote); };
        __block void (^worker)(NSNotification *) = late;
        [NSThread detachNewThreadWithBlock:^{ @autoreleasepool {
            worker((id)held);
            worker = nil;
            dispatch_semaphore_signal(done);
        }}];
        BOOL admitted = dispatch_semaphore_wait(entered, dispatch_time(DISPATCH_TIME_NOW, test_limit)) == 0;
        check(admitted, "a real admitted callback is held before it can finish classification");
        bool fresh = true;
        check(union_focus_window_confirm_ack((__bridge void *)p, 0, focus_test_timely, &fresh) == 5,
              "an overlapping unclassified activation is not a green admission");
        int32_t result = union_focus_window_destroy((void *)CFBridgingRetain(p));
        check(result == -3 && center.removals == 1, "deregistration alone cannot report successful cleanup while callback is held");
        check(lateNote.reads == 0, "admission is already closed when deregistering the observer");
        check(dispatch_semaphore_wait(done, DISPATCH_TIME_NOW) != 0, "cleanup did not mistake held work for completion");
        dispatch_semaphore_signal(release);
        check(dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, test_limit)) == 0 && held.reads == 1,
              "the admitted callback can finish independently after the bounded stop");
        printf("{\"case\":\"focus_observer_held\",\"cleanup\":%d,\"late_reads\":%u}\n", result, lateNote.reads);
    }
    @autoreleasepool {
        check(weakOwner == nil && weakMailbox != nil, "late copy retains only its observation state, not the native owner");
        late((id)lateNote);
        check(lateNote.reads == 0, "late callback stays inert after owner disposal");
    }
    late = nil;
    check(weakMailbox == nil, "releasing the last copy releases the mailbox");

    FocusTestProbe *p = focus_test_probe(NO);
    focus_workspace_callback(p.transitions, p.current)(focus_foreign_note());
    check(union_focus_window_destroy((void *)CFBridgingRetain(p)) == 0,
          "completed mailbox callbacks allow normal cleanup");
}

static void focus_order_tests(void) {
    test_focus_sticky_exit();
    test_focus_queued_reentry();
    test_focus_green_epoch();
    test_focus_final_cutoff(NO);
    test_focus_final_cutoff(YES);
    test_focus_observer_drain();
}

// Only the viewer attachment and pump use these objects; no NSWindow or NSApp.
@interface ViewerClickEvent : NSObject
@property CGFloat deltaX, deltaY;
@property NSEventType type;
@property NSInteger buttonNumber;
@property(weak) NSWindow *window;
@property NSPoint locationInWindow;
@property NSInteger clickCount;
@property NSEventModifierFlags modifierFlags;
@property NSEventMask association;
@property NSTimeInterval timestamp;
@property NSInteger eventNumber;
@end
@implementation ViewerClickEvent
- (NSEventMask)associatedEventsMask {
    check(_type == NSEventTypeLeftMouseDown || _type == NSEventTypeLeftMouseUp,
          "read pressure association only on the accepted mouse edges");
    return _association;
}
@end

@interface ViewerPressureEvent : NSObject
@property(weak) NSWindow *window;
@property NSInteger stage;
@property CGFloat stageTransition;
@property NSTimeInterval timestamp;
@end
@implementation ViewerPressureEvent
- (NSEventType)type { return NSEventTypePressure; }
@end

static ViewerClickEvent *viewer_click(NSWindow *window, NSEventType type, NSPoint point) {
    ViewerClickEvent *event = [ViewerClickEvent new];
    event.window = window;
    event.type = type;
    event.locationInWindow = point;
    event.clickCount = 1;
    return event;
}

static FocusTestShiftTick viewer_tick(UnionProbeWindow *p, FocusTestApp *app,
                                     const uint64_t *ack, NSArray *events, uint32_t *tapReady) {
    app.pumpEvents = events;
    app.sent = [NSMutableArray array];
    app.dequeues = app.updates = app.peeks = 0;
    focus_runloop_turns = focus_transaction_flushes = 0;
    focus_pump_application = (id)app;
    FocusTestShiftTick tick = {UINT32_MAX, UINT32_MAX, UINT64_MAX};
    uint32_t readiness = UINT32_MAX;
    int32_t status = union_window_trial_pump((__bridge void *)p, ack, &tick.flags, &tick.epoch, &tick.edge, &readiness);
    if (tapReady) *tapReady = readiness;
    else check(readiness == 0, "held viewer never publishes tap intent");
    focus_pump_application = nil;
    check(status == 0, "viewer tick completed");
    BOOL stoppedBeforePump = (tick.flags & FocusTickClosed) && !app.dequeues && !app.updates;
    check(!app.peeks && (stoppedBeforePump || (app.dequeues == events.count + 1 &&
          [app.sent isEqualToArray:events] && app.updates == 1)) &&
          focus_runloop_turns == app.updates && focus_transaction_flushes == app.updates,
          "viewer tick uses one ordinary pump and dispatches the original queue, without peeking");
    return tick;
}

static bool viewer_timely(const void *p) { return *(const bool *)p; }

static void viewer_shift_tests(void) {
    const bool timely = true;
    for (unsigned kind = 0; kind < 19; ++kind) { @autoreleasepool {
        UnionProbeWindow *p = [UnionProbeWindow new];
        FocusTestApp *app = [FocusTestApp new];
        FocusTestWindow *window = [FocusTestWindow new];
        FocusTestWindow *foreign = [FocusTestWindow new];
        FocusTestContent *view = [FocusTestContent new];
        FocusTestPainting *paint = [FocusTestPainting new];
        view.window = (id)window;
        view.layer = paint;
        view.bounds = view.visibleRect = NSMakeRect(0, 0, 100, 100);
        window.contentView = (id)view;
        window.contentLayoutRect = NSMakeRect(0, 0, 100, 100);
        window.visible = window.keyWindow = app.active = YES;
        window.occlusionState = NSWindowOcclusionStateVisible;
        app.keyWindow = (id)window;
        p.stream = YES;
        p.window = (id)window;
        app.viewerOwner = p;
        if (kind == 18) {
            paint.onPaint = ^{ fault(); }; // Throw after publishing delegate, observer, and cue.
            BOOL threw = NO;
            @try { (void)attach_viewer_trial(p, (id)app, NO); }
            @catch (NSException *exception) { (void)exception; threw = YES; }
            check(threw && p->viewerTrial && window.delegate == p->viewerTrial,
                  "failed partial attachment leaves the exact owner available for constructor unwind");
            unsigned closedBefore = close_calls;
            check(cleanup_window(p) == -2 && !window.delegate && !p->viewerTrial && close_calls == closedBefore + 1,
                  "failed cue cleanup still detaches a partial attachment and closes its exact window");
            continue;
        }
        check(attach_viewer_trial(p, (id)app, NO) && window.delegate == p->viewerTrial && paint.paints == 1,
              "viewer attachment pins the existing window/content and installs one neutral cue");
        if (!p->viewerTrial) continue; // API-scaffold RED can finish all cases.
        void *raw = (__bridge void *)p;
        ViewerClickEvent *down = viewer_click((id)(kind == 1 ? foreign : window), NSEventTypeLeftMouseDown,
                                             kind == 2 ? NSMakePoint(150, 150) : NSMakePoint(20, 30));
        ViewerClickEvent *up = viewer_click((id)window, NSEventTypeLeftMouseUp, NSMakePoint(20, 30));
        FocusTestShiftTick initial = viewer_tick(p, app, NULL, @[down, up], NULL);
        if (kind == 1 || kind == 2) {
            check(initial.flags != 7 && !initial.edge && paint.paints == 1,
                  "foreign or non-content click cannot admit");
        } else {
            check(initial.flags == 7 && !initial.edge, "fresh exact content click admits only local focus");
            uint64_t ack = initial.epoch;
            const uint64_t stale = ack + 1;
            unsigned disposal = 0;
            if (kind != 3) {
                focus_pump_application = (id)app;
                if (kind == 11) app.pending = @[@"queued"];
                if (kind == 16) {
                    __weak FocusTestWindow *weakWindow = window;
                    paint.onPaint = ^{ focus_test_schedule_pool_disposal(^{ weakWindow.keyWindow = NO; }); };
                }
                const int32_t admitted = union_window_trial_confirm(raw, kind == 12 ? stale : ack, viewer_timely, &timely);
                focus_pump_application = nil;
                check(admitted == ((kind == 11 || kind == 12 || kind == 16) ? FocusIneligible : FocusAdmitted),
                      "cue requires exact current native epoch, an empty queue, and a clean terminal pool");
                check(paint.paints == ((kind == 11 || kind == 12) ? 1U : 2U), "stale or pending-event ACK does not paint the cue");
                app.pending = nil;
            }
            FocusTestEvent *edge = focus_test_shift((id)(kind == 5 ? foreign : window),
                kind == 13 ? 0 : (NSEventModifierFlagShift | test_left_shift_bit));
            if (kind == 6) p.window = (id)foreign;
            if (kind == 14) window.contentView = (id)[FocusTestContent new];
            if (kind == 15) [NSNotificationCenter.defaultCenter
                postNotificationName:NSApplicationWillResignActiveNotification object:app];
            if (kind == 17) [NSNotificationCenter.defaultCenter
                postNotificationName:NSApplicationWillResignActiveNotification object:[FocusTestApp new]];
            if (kind == 7) [(id<NSWindowDelegate>)window.delegate windowWillClose:
                [NSNotification notificationWithName:NSWindowWillCloseNotification object:window]];
            if (kind == 8 || kind == 9) {
                __weak FocusTestWindow *weakWindow = window;
                __block unsigned drainCount = 0;
                app.duringSend = ^(NSEvent *event) {
                    (void)event;
                    focus_test_schedule_pool_disposal(^{
                        ++drainCount;
                        weakWindow.keyWindow = NO;
                    });
                };
                FocusTestShiftTick result = viewer_tick(p, app, &ack, kind == 8 ? @[edge] : @[[FocusTestEvent new]], NULL);
                disposal = drainCount;
                check(disposal == 1 && result.flags & FocusTickLost && result.epoch == 0 && result.edge == 0,
                      "real event-pool disposal revokes the exact owner even on an empty sample");
                app.duringSend = nil;
                window.keyWindow = YES;
                FocusTestShiftTick later = viewer_tick(p, app, &ack, @[], NULL);
                check(later.flags & FocusTickLost && !later.epoch && !later.edge, "later good ownership never rearms a lost viewer");
            } else {
                NSArray *events = kind == 10 ? @[edge, edge] : @[edge];
                FocusTestShiftTick result = viewer_tick(p, app, kind == 4 ? &stale : &ack, events, NULL);
                unsigned accepted = kind == 0 || kind == 17 ? 1 : kind == 13 ? 2 : 0;
                check(result.edge == accepted, "only the allowed exact-window acknowledged edge survives the pump");
                if (accepted) check(result.flags == 7 && result.epoch == ack && edge.keyReads == 1 && edge.modifierReads == 1,
                                    "one event yields one exact Left Shift sample");
                if (!accepted && kind != 10)
                    check(!edge.keyReads && !edge.modifierReads, "unarmed or foreign ownership does not sample the key");
                if (kind == 7) check(result.flags & FocusTickClosed, "close latch is independent of sample and visibility");
                if (kind == 10) check(result.flags & FocusTickLost, "two ordered edges veto instead of coalescing");
            }
        }
        paint.onPaint = nil;
        unsigned beforeClear = paint.paints;
        check(cleanup_window(p) == 0 && window.delegate == nil && p->viewerTrial == nil && paint.paints == beforeClear + 1,
              "viewer disarms the cue and detaches the exact delegate before owner disposal");
    }}
    check(NSApp == nil, "viewer shift fixture did not initialize NSApplication");
    printf("{\"viewer_shift_doubles\":19,\"failures\":%u,\"ui_windows_created\":0}\n", failures);
}

static int32_t viewer_tap_confirm(UnionProbeWindow *p, FocusTestApp *app, uint64_t epoch) {
    const bool timely = true;
    focus_pump_application = (id)app;
    int32_t result = union_window_trial_confirm((__bridge void *)p, epoch, viewer_timely, &timely);
    focus_pump_application = nil;
    return result;
}

enum {
    MixedDown, MixedUp, OrdinaryStageOne, ReleaseBeforeUp, ReleaseAfterUp,
    ForceStage, UnknownPressureStage, UnassociatedDown, UnassociatedUp, ForeignPressure, NilPressure,
    TerminalWithoutClick, TerminalWithoutStageOne, StageOneAfterUp, DuplicateRelease,
    MismatchedBeforeUp, MismatchedAfterUp, NonadjacentRelease, ReleaseAfterShiftDown,
    PressureAfterTap, PressureAfterAck, MismatchedClickSequence, TapSourceCaseCount,
};

static ViewerPressureEvent *viewer_pressure(NSWindow *window, NSInteger stage, NSTimeInterval timestamp) {
    ViewerPressureEvent *event = [ViewerPressureEvent new];
    event.window = window;
    event.stage = stage;
    event.timestamp = timestamp;
    event.stageTransition = stage == 1 ? 0.5 : 0; // Progress toward stage 2 is not stage 2.
    return event;
}

static void viewer_tap_source_case(UnionProbeWindow *p, FocusTestApp *app, NSWindow *foreign,
        FocusTestPainting *paint, ViewerClickEvent *down, ViewerClickEvent *up,
        FocusTestEvent *leftDown, FocusTestEvent *leftUp, unsigned kind) {
    const char *names[] = {
        "mixed Down: sticky loss, no local intent or matching ACK",
        "mixed Up: sticky loss, no local intent or matching ACK",
        "ordinary stage-one: local tap and original matching ACK",
        "release before Up: local tap and original matching ACK",
        "release after Up: local tap and original matching ACK",
        "stage two", "unknown pressure stage", "unassociated Down", "unassociated Up",
        "foreign pressure", "nil-window pressure", "terminal cannot seed a click", "terminal without stage one",
        "stage one after Up", "duplicate release", "mismatched release before Up",
        "mismatched release after Up", "nonadjacent release", "release after first Shift edge",
        "pressure after local tap", "pressure after ACK",
        "different ordinary mouse-up sequence: sticky loss before any Shift read or ACK",
    };
    UnionFocusStamp expected;
    check(focus_transition_stamp(p->viewerTrial->transitions, &expected), "original viewer mailbox is available");
    const uint64_t epoch = expected.epoch;
    NSWindow *window = p.window;
    ViewerPressureEvent *first = viewer_pressure(window, 1, 21);
    ViewerPressureEvent *progress = viewer_pressure(window, 1, 22);
    ViewerPressureEvent *terminal = viewer_pressure(window, 0, 23);
    down.timestamp = 20;
    up.timestamp = 23; // Model SDK-simultaneous generation, not guaranteed hardware dequeue ordering.
    down.association = up.association = NSEventMaskPressure;
    if (kind == MixedDown) leftDown.flags |= test_right_shift_bit;
    if (kind == MixedUp) leftUp.flags = NSEventModifierFlagShift | test_right_shift_bit;
    if (kind == UnassociatedDown) down.association = 0;
    if (kind == UnassociatedUp) up.association = 0;
    if (kind == ForeignPressure || kind == NilPressure) first.window = kind == ForeignPressure ? foreign : nil;
    if (kind == ForceStage || kind == UnknownPressureStage) progress.stage = kind == ForceStage ? 2 : 3;
    if (kind == MismatchedBeforeUp || kind == MismatchedAfterUp) terminal.timestamp = 23.001;

    const unsigned before = failures;
    uint32_t ready = UINT32_MAX;
    NSArray *events = @[down, first, up, leftDown, leftUp];
    switch (kind) {
        case MixedDown: case MixedUp: events = @[down, up, leftDown, leftUp]; break;
        case OrdinaryStageOne: case ForceStage: case UnknownPressureStage:
            events = @[down, first, progress, up, leftDown, leftUp]; break;
        case ReleaseBeforeUp:
            (void)viewer_tick(p, app, NULL, @[down, first, terminal], &ready);
            events = @[up, leftDown, leftUp]; break;
        case ReleaseAfterUp:
            (void)viewer_tick(p, app, NULL, @[down, first, up], &ready);
            events = @[terminal, leftDown, leftUp]; break;
        case UnassociatedUp: case MismatchedAfterUp:
            events = @[down, first, up, terminal, leftDown, leftUp]; break;
        case TerminalWithoutClick: events = @[terminal, leftDown, leftUp]; break;
        case TerminalWithoutStageOne: events = @[down, up, terminal, leftDown, leftUp]; break;
        case StageOneAfterUp: events = @[down, up, first, leftDown, leftUp]; break;
        case DuplicateRelease: events = @[down, first, terminal, up, terminal, leftDown, leftUp]; break;
        case MismatchedBeforeUp: events = @[down, first, terminal, up, leftDown, leftUp]; break;
        case NonadjacentRelease: {
            FocusTestEvent *move = focus_test_event(window, NSEventTypeMouseMoved, 0, NO);
            events = @[down, first, up, move, terminal, leftDown, leftUp]; break;
        }
        case ReleaseAfterShiftDown: events = @[down, first, up, leftDown, terminal, leftUp]; break;
        case PressureAfterTap: events = @[down, up, leftDown, leftUp, terminal]; break;
        case MismatchedClickSequence: {
            up.eventNumber = down.eventNumber + 1;
            FocusTestShiftTick press = viewer_tick(p, app, NULL, @[down], &ready);
            check(!ready && !press.flags && !press.edge && p->viewerTrial->down && !p->viewerTrial->clicked,
                  "the exact physical viewer holds only a provisional press across pumps");
            events = @[up, leftDown, leftUp]; break;
        }
        case PressureAfterAck: {
            FocusTestShiftTick pre = viewer_tick(p, app, NULL, @[down, up, leftDown, leftUp], &ready);
            check(ready == 1 && pre.flags == 7 && pre.epoch == epoch && !pre.edge && paint.paints == 1 &&
                  viewer_tap_confirm(p, app, epoch) == FocusAdmitted && paint.paints == 2,
                  "late pressure witness first reaches the original matching ACK");
            events = @[terminal]; break;
        }
        default: break;
    }
    const uint64_t *ack = kind == PressureAfterAck ? &epoch : NULL;
    FocusTestShiftTick tick = viewer_tick(p, app, ack, events, &ready);
    const uint32_t firstReady = ready;
    const uint32_t firstFlags = tick.flags;
    int32_t confirmed = 0;
    if (kind >= OrdinaryStageOne && kind <= ReleaseAfterUp) {
        BOOL local = ready == 1 && tick.flags == 7 && tick.epoch == epoch && !tick.edge &&
            leftDown.keyReads == 1 && leftUp.keyReads == 1 && paint.paints == 1;
        FocusTestShiftTick pending = viewer_tick(p, app, NULL, @[], &ready);
        local = local && ready == 1 && pending.flags == 7 && pending.epoch == epoch && !pending.edge;
        confirmed = viewer_tap_confirm(p, app, epoch);
        FocusTestShiftTick post = viewer_tick(p, app, &epoch, @[], &ready);
        check(local && confirmed == FocusAdmitted && paint.paints == 2 &&
              ready == 1 && post.flags == 7 && post.epoch == epoch && !post.edge, names[kind]);
    } else if (kind == TerminalWithoutClick) {
        confirmed = viewer_tap_confirm(p, app, epoch);
        check(!ready && !tick.epoch && !tick.edge && !p->viewerTrial->clicked && !p->viewerTrial->down &&
              paint.paints == 1 && confirmed == FocusIneligible, names[kind]);
    } else {
        BOOL lost = !ready && !tick.epoch && !tick.edge && (tick.flags & FocusTickLost);
        FocusTestShiftTick pending = viewer_tick(p, app, ack, @[], &ready);
        lost = lost && !ready && !pending.epoch && !pending.edge && (pending.flags & FocusTickLost);
        // Try the in-order ACK before any extra key event could veto the pair independently.
        if (kind != PressureAfterAck) confirmed = viewer_tap_confirm(p, app, epoch);
        FocusTestEvent *cleanDown = focus_test_shift(window, NSEventModifierFlagShift | test_left_shift_bit);
        FocusTestEvent *cleanUp = focus_test_shift(window, 0);
        FocusTestShiftTick later = viewer_tick(p, app, ack, @[cleanDown, cleanUp], &ready);
        check(lost && !ready && !later.epoch && !later.edge && (later.flags & FocusTickLost) &&
              !cleanDown.keyReads && !cleanUp.keyReads &&
              (kind != MismatchedClickSequence || (!leftDown.keyReads && !leftUp.keyReads)) &&
              (kind == PressureAfterAck || confirmed == FocusIneligible) &&
              paint.paints == (kind == PressureAfterAck ? 2U : 1U), names[kind]);
    }
    printf("{\"viewer_tap_source_case\":\"%s\",\"first_ready\":%u,\"first_flags\":%u,\"confirm\":%d,\"failures\":%u}\n",
           names[kind], firstReady, firstFlags, confirmed, failures - before);
}

static void viewer_tap_tests(void) {
    enum { OneTurn, SplitPair, EarlyPair, HeldAtClick, OrphanUp, BetweenClickEdges, RepeatDown,
           AggregateOnly, SideOnly, Foreign, RightShift, SecondTap, FocusLoss, EpochLoss,
           WindowReplacement, ViewReplacement, Close, Drag, Unknown, PoolLoss, AckLoss,
           PendingEvent, StalePostAck, ExtraPostAck, ClickOnly, DownOnly, CaseCount };
    for (unsigned kind = 0; kind < CaseCount + TapSourceCaseCount; ++kind) { @autoreleasepool {
        UnionProbeWindow *p = [UnionProbeWindow new];
        FocusTestApp *app = [FocusTestApp new];
        FocusTestWindow *window = [FocusTestWindow new];
        FocusTestWindow *foreign = [FocusTestWindow new];
        FocusTestContent *view = [FocusTestContent new];
        FocusTestPainting *paint = [FocusTestPainting new];
        view.window = (id)window;
        view.layer = paint;
        view.bounds = view.visibleRect = window.contentLayoutRect = NSMakeRect(0, 0, 100, 100);
        window.contentView = (id)view;
        window.visible = window.keyWindow = app.active = YES;
        window.occlusionState = NSWindowOcclusionStateVisible;
        app.keyWindow = (id)window;
        p.stream = YES;
        p.window = (id)window;
        app.viewerOwner = p;
        check(attach_viewer_trial(p, (id)app, YES), "tap uses the existing exact viewer attachment");
        ViewerClickEvent *down = viewer_click((id)window, NSEventTypeLeftMouseDown, NSMakePoint(20, 30));
        ViewerClickEvent *up = viewer_click((id)window, NSEventTypeLeftMouseUp, NSMakePoint(20, 30));
        down.eventNumber = up.eventNumber = 41;
        FocusTestEvent *leftDown = focus_test_shift((id)window, NSEventModifierFlagShift | test_left_shift_bit);
        FocusTestEvent *leftUp = focus_test_shift((id)window, 0);
        if (kind >= CaseCount) {
            viewer_tap_source_case(p, app, (id)foreign, paint, down, up, leftDown, leftUp, kind - CaseCount);
            check(cleanup_window(p) == 0 && !window.delegate && !p->viewerTrial,
                  "tap source cases use the existing viewer teardown");
            continue;
        }
        FocusTestEvent *cross = focus_test_shift((id)foreign, leftDown.flags);
        FocusTestEvent *unclear = focus_test_shift((id)window,
            kind == AggregateOnly ? NSEventModifierFlagShift : test_left_shift_bit);
        FocusTestEvent *right = focus_test_shift((id)window, NSEventModifierFlagShift | test_right_shift_bit);
        right.physicalKey = kVK_RightShift;
        uint32_t ready = UINT32_MAX;
        NSArray *events = @[down, up];
        switch (kind) {
            case OneTurn: events = @[down, up, leftDown, leftUp]; break;
            case EarlyPair: events = @[leftDown, leftUp, down, up]; break;
            case HeldAtClick:
                down.modifierFlags = up.modifierFlags = leftDown.flags;
                events = @[down, up, leftUp]; break;
            case OrphanUp: events = @[down, up, leftUp]; break;
            case BetweenClickEdges: events = @[down, leftDown, up, leftUp]; break;
            case RepeatDown: events = @[down, up, leftDown, leftDown, leftUp]; break;
            case AggregateOnly: case SideOnly: events = @[down, up, unclear, leftUp]; break;
            case Foreign: events = @[down, up, cross, leftUp]; break;
            case RightShift: events = @[down, up, right, leftDown, leftUp]; break;
            case SecondTap: events = @[down, up, leftDown, leftUp, leftDown, leftUp]; break;
            case DownOnly: events = @[down, up, leftDown]; break;
            default: break;
        }
        FocusTestShiftTick tick = viewer_tick(p, app, NULL, events, &ready);
        check(tick.edge == 0, "tap pre-ACK never exposes a Shift sample");
        if (kind == EarlyPair || kind == ClickOnly || kind == DownOnly) {
            check(!ready && tick.flags == 7 && (kind != EarlyPair || (!leftDown.keyReads && !leftUp.keyReads)),
                  "early pair, click alone, or incomplete tap cannot arm");
            check(viewer_tap_confirm(p, app, tick.epoch) == FocusIneligible && paint.paints == 1,
                  "even a supplied ACK cannot confirm an incomplete gesture");
        } else if (kind >= HeldAtClick && kind <= SecondTap) {
            check(!ready && (tick.flags & FocusTickLost) && !tick.epoch && !cross.keyReads,
                  "conflicting, orphaned, ambiguous or extra edges cause sticky loss without foreign key reads");
            tick = viewer_tick(p, app, NULL, @[leftDown, leftUp], &ready);
            check(!ready && (tick.flags & FocusTickLost) && !tick.edge && !tick.epoch,
                  "a later valid pair does not rearm the episode");
        } else {
            uint64_t epoch = tick.epoch;
            if (kind != OneTurn) {
                check(!ready && tick.flags == 7, "exact click alone is not a tap");
                tick = viewer_tick(p, app, NULL, @[leftDown], &ready);
                check(!ready && !tick.edge && tick.flags == 7 && tick.epoch == epoch,
                      "Down alone cannot arm and preserves the exact click owner");
                if (kind == FocusLoss) window.keyWindow = NO;
                if (kind == EpochLoss) [NSNotificationCenter.defaultCenter
                    postNotificationName:NSApplicationWillResignActiveNotification object:app];
                if (kind == WindowReplacement) p.window = (id)foreign;
                if (kind == ViewReplacement) window.contentView = (id)[FocusTestContent new];
                if (kind == Close) [(id<NSWindowDelegate>)window.delegate windowWillClose:
                    [NSNotification notificationWithName:NSWindowWillCloseNotification object:window]];
                if (kind == PoolLoss) {
                    __weak FocusTestWindow *weakWindow = window;
                    app.duringSend = ^(NSEvent *event) {
                        (void)event;
                        focus_test_schedule_pool_disposal(^{ weakWindow.keyWindow = NO; });
                    };
                }
                NSArray *tail = @[leftUp];
                if (kind == Drag) tail = @[leftUp, viewer_click((id)window, NSEventTypeLeftMouseDragged, NSZeroPoint)];
                if (kind == Unknown) tail = @[leftUp, [FocusTestEvent new]];
                tick = viewer_tick(p, app, NULL, tail, &ready);
                app.duringSend = nil;
            }
            if (kind >= FocusLoss && kind <= PoolLoss) {
                check(!ready && !tick.edge && !tick.epoch && (tick.flags & (FocusTickLost | FocusTickClosed)),
                      "focus, mailbox, identity, close, drag or pool loss vetoes the local pair");
                window.keyWindow = YES;
                p.window = (id)window;
                window.contentView = (id)view;
                tick = viewer_tick(p, app, NULL, @[], &ready);
                check(!ready && !tick.edge && !tick.epoch, "later restored ownership cannot clear a tap veto");
            } else {
                check(ready == 1 && !tick.edge && tick.flags == 7 && tick.epoch == epoch &&
                      leftDown.keyReads == 1 && leftUp.keyReads == 1 && paint.paints == 1,
                      "same-window Down+Up before ACK publishes a single local readiness, not a key sample or cue");
                tick = viewer_tick(p, app, NULL, @[], &ready);
                check(ready == 1 && !tick.edge && tick.epoch == epoch,
                      "empty pending-Acquire turn revalidates the same complete tap");
                if (kind == AckLoss) {
                    __weak FocusTestWindow *weakWindow = window;
                    paint.onPaint = ^{ focus_test_schedule_pool_disposal(^{ weakWindow.keyWindow = NO; }); };
                }
                if (kind == PendingEvent) app.pending = @[@"queued"];
                BOOL rejectsAck = kind == AckLoss || kind == PendingEvent;
                check(viewer_tap_confirm(p, app, epoch) == (rejectsAck ? FocusIneligible : FocusAdmitted),
                      "completed tap still requires the original native ACK checks");
                unsigned reads = leftDown.keyReads + leftUp.keyReads;
                const uint64_t post = kind == StalePostAck ? epoch + 1 : epoch;
                tick = viewer_tick(p, app, &post, kind == ExtraPostAck ? @[leftDown] : @[], &ready);
                const BOOL veto = rejectsAck || kind == StalePostAck || kind == ExtraPostAck;
                check(!tick.edge && ready == !veto && (veto ? (tick.flags & FocusTickLost) != 0 : tick.epoch == epoch) &&
                      leftDown.keyReads + leftUp.keyReads == reads,
                      "post-ACK turn revalidates the intent without a new keyboard sample");
            }
        }
        paint.onPaint = nil;
        check(cleanup_window(p) == 0 && !window.delegate && !p->viewerTrial,
              "tap uses the existing viewer teardown");
        printf("{\"viewer_tap_case\":%u}\n", kind);
    }}
    check(NSApp == nil, "tap doubles did not initialize NSApplication");
    printf("{\"viewer_tap_doubles\":%u,\"failures\":%u,\"ui_windows_created\":0}\n", CaseCount, failures);
    printf("{\"viewer_tap_source_doubles\":%u,\"failures\":%u,\"ui_windows_created\":0}\n", TapSourceCaseCount, failures);
}

@interface TapPromptTestLayer : NSObject
@property(nonatomic, copy) NSString *string;
@property unsigned writes;
@property unsigned removals;
- (void)removeFromSuperlayer;
@end
@implementation TapPromptTestLayer
@synthesize string = _string;
- (void)setString:(NSString *)text { _string = [text copy]; ++_writes; }
- (void)removeFromSuperlayer { ++_removals; }
@end

static void viewer_tap_prompt_tests(void) {
    for (unsigned resign = 0; resign < 2; ++resign) { @autoreleasepool {
        UnionProbeWindow *p = [UnionProbeWindow new];
        FocusTestApp *app = [FocusTestApp new];
        FocusTestWindow *window = [FocusTestWindow new];
        FocusTestContent *view = [FocusTestContent new];
        FocusTestPainting *paint = [FocusTestPainting new];
        TapPromptTestLayer *label = [TapPromptTestLayer new];
        view.window = (id)window;
        view.layer = paint;
        view.bounds = view.visibleRect = window.contentLayoutRect = NSMakeRect(0, 0, 100, 100);
        window.contentView = (id)view;
        window.visible = YES;
        window.occlusionState = NSWindowOcclusionStateVisible;
        p.stream = YES;
        p.window = (id)window;
        app.viewerOwner = p;
        check(attach_viewer_trial(p, (id)app, YES), "attach the exact tap owner");
        p->viewerTrial->statusText = (id)label;
        label.string = @"Activate Union to begin";
        ViewerClickEvent *down = viewer_click((id)window, NSEventTypeLeftMouseDown, NSMakePoint(20, 30));
        ViewerClickEvent *up = viewer_click((id)window, NSEventTypeLeftMouseUp, NSMakePoint(20, 30));
        FocusTestEvent *leftDown = focus_test_shift((id)window, NSEventModifierFlagShift | test_left_shift_bit);
        FocusTestEvent *leftUp = focus_test_shift((id)window, 0);
        uint32_t ready = UINT32_MAX;
        FocusTestShiftTick tick = viewer_tick(p, app, NULL, @[down, up, leftDown, leftUp], &ready);
        check(tick.flags == 0 && !ready && !leftDown.keyReads && label.writes == 1 &&
              [label.string isEqualToString:@"Activate Union to begin"],
              "a visible but inactive window does not show keyboard readiness or read Shift");

        __weak FocusTestApp *weakApp = app;
        app.duringSend = ^(NSEvent *event) {
            if (event == (id)down) {
                window.keyWindow = weakApp.active = YES;
                weakApp.keyWindow = (id)window;
            }
        };
        tick = viewer_tick(p, app, NULL, @[down, up, leftDown, leftUp], &ready);
        app.duringSend = nil;
        check(!tick.flags && !ready && !leftDown.keyReads && label.writes == 1,
              "activation-only click does not enter a tap episode or publish a prompt prematurely");
        (void)viewer_tick(p, app, NULL, @[], &ready);
        check([label.string isEqualToString:@"Click inside this window"] && label.writes == 2,
              "the existing focus observation shows the next action after activation");
        (void)viewer_tick(p, app, NULL, @[], &ready);
        check(label.writes == 2, "steady status does not write on every pump turn");

        tick = viewer_tick(p, app, NULL, @[down], &ready);
        check(tick.flags == 0 && !ready, "mouse-down alone never completes the click");
        (void)viewer_tick(p, app, NULL, @[], &ready);
        check([label.string isEqualToString:@"Release the click"], "mouse-down and accepted click are distinct");
        tick = viewer_tick(p, app, NULL, @[up], &ready);
        uint64_t epoch = tick.epoch;
        check(tick.flags == 7 && !ready && !tick.edge && paint.paints == 1 &&
              ![label.string hasPrefix:@"Click accepted"], "the current pump publishes click authority before queuing its text");
        if (resign) {
            // The own-app observer saw a transition; by the next empty turn
            // the same window already looks active/key again. Keep the real
            // mailbox invalidation distinct from a direct loss-bit injection.
            UnionFocusStamp saved = p->viewerTrial->click;
            [NSNotificationCenter.defaultCenter postNotificationName:NSApplicationWillResignActiveNotification object:app];
            UnionFocusStamp now;
            check(app.active && app.keyWindow == (id)window && window.keyWindow &&
                  !p->viewerTrial->vetoes && focus_transition_stamp(p->viewerTrial->transitions, &now) &&
                  now.foreign != saved.foreign, "observer invalidates queued text before the veto bit is set");
            unsigned writes = label.writes;
            tick = viewer_tick(p, app, NULL, @[], &ready);
            check((tick.flags & FocusTickLost) && !ready && !tick.edge && !tick.epoch && paint.paints == 1,
                  "the original final fence still revokes an apparently restored owner");
            check(label.writes == writes + 1 && [label.string isEqualToString:@"Input stopped"],
                  "empty next pump must never show queued Shift text after an observed resign");
            check(cleanup_window(p) == 0 && label.removals == 1, "stale prompt path tears down normally");
            continue;
        }
        (void)viewer_tick(p, app, NULL, @[], &ready);
        check([label.string isEqualToString:@"Click accepted — press Left Shift once"] && paint.paints == 1,
              "a completed click prompts for Shift without painting the ACK cue");

        tick = viewer_tick(p, app, NULL, @[leftDown], &ready);
        check(tick.flags == 7 && !ready && !tick.edge && paint.paints == 1, "Shift Down is still local");
        (void)viewer_tick(p, app, NULL, @[], &ready);
        check([label.string isEqualToString:@"Release Left Shift"], "Shift Down prompts for release");
        tick = viewer_tick(p, app, NULL, @[leftUp], &ready);
        check(tick.flags == 7 && ready && !tick.edge && paint.paints == 1, "complete tap publishes local intent only");
        (void)viewer_tick(p, app, NULL, @[], &ready);
        check([label.string isEqualToString:@"Tap received — waiting for Windows"] && paint.paints == 1,
              "completed local tap is not a Windows ACK");
        check(viewer_tap_confirm(p, app, epoch) == FocusAdmitted && paint.paints == 2,
              "only the original confirmed ACK paints green");
        tick = viewer_tick(p, app, &epoch, @[], &ready);
        check(tick.flags == 7 && ready && !tick.edge && paint.paints == 2 &&
              [label.string isEqualToString:@"Windows granted input permission"],
              "the green label names the grant and does not claim key delivery");
        tick = viewer_tick(p, app, &epoch, @[leftDown], &ready);
        check((tick.flags & FocusTickLost) && !ready && !tick.edge &&
              [label.string isEqualToString:@"Input stopped"], "a known veto takes precedence over queued guidance");
        check(cleanup_window(p) == 0 && label.removals == 1 && !window.delegate && !p->viewerTrial && paint.paints == 3,
              "teardown removes the label and independently resets the ACK cue");
    }}
    check(NSApp == nil, "tap guidance doubles do not initialize AppKit or open windows");
    printf("{\"viewer_tap_prompt\":1,\"failures\":%u,\"ui_windows_created\":0}\n", failures);
}

static void viewer_button_rejects_physical_test(void) {
    UnionProbeWindow *p = [UnionProbeWindow new];
    FocusTestApp *app = [FocusTestApp new];
    FocusTestWindow *window = [FocusTestWindow new];
    FocusTestContent *view = [FocusTestContent new];
    view.window = (id)window;
    view.layer = [FocusTestPainting new];
    view.bounds = view.visibleRect = window.contentLayoutRect = NSMakeRect(0, 0, 100, 100);
    window.contentView = (id)view;
    window.visible = window.keyWindow = app.active = YES;
    window.occlusionState = NSWindowOcclusionStateVisible;
    app.keyWindow = (id)window;
    p.window = (id)window;
    p.stream = YES;
    app.viewerOwner = p;
    check(attach_viewer_trial(p, (id)app, 2), "attach explicit button mode to the original viewer");
    ViewerClickEvent *down = viewer_click((id)window, NSEventTypeLeftMouseDown, NSMakePoint(20, 30));
    ViewerClickEvent *up = viewer_click((id)window, NSEventTypeLeftMouseUp, NSMakePoint(20, 30));
    FocusTestEvent *leftDown = focus_test_shift((id)window, NSEventModifierFlagShift | test_left_shift_bit);
    FocusTestEvent *leftUp = focus_test_shift((id)window, 0);
    uint32_t ready = UINT32_MAX;
    FocusTestShiftTick tick = viewer_tick(p, app, NULL, @[down, up, leftDown, leftUp], &ready);
    check(!tick.flags && !ready && !tick.edge && !leftDown.keyReads && !leftUp.keyReads,
          "physical click/Shift composition cannot produce readiness or key reads in button mode");
    check(cleanup_window(p) == 0 && !window.delegate, "physical confusion drains the same viewer attachment");
}

@interface ViewerButtonTestContent : FocusTestContent
@property(weak) NSView *target;
- (NSView *)superview;
- (NSView *)hitTest:(NSPoint)point;
@end
@implementation ViewerButtonTestContent
- (NSView *)superview { return nil; }
- (NSView *)hitTest:(NSPoint)point {
    return NSPointInRect(point, NSMakeRect(10, 20, 30, 30)) ? _target : nil;
}
@end

@interface ViewerButtonTestView : UnionViewerButton
@property(weak) NSWindow *testWindow;
@property(weak) NSView *testSuperview;
@end
@implementation ViewerButtonTestView
- (NSWindow *)window { return _testWindow; }
- (NSView *)superview { return _testSuperview; }
- (BOOL)isHiddenOrHasHiddenAncestor { return NO; }
- (void)removeFromSuperview { _testSuperview = nil; }
@end

static void *test_button_window_factory(UnionWindowPlacement placement) {
    (void)placement;
    UnionProbeWindow *p = [UnionProbeWindow new];
    p.stream = YES;
    return (void *)CFBridgingRetain(p);
}

static BOOL test_button_filter_active(void) {
    return !viewer_button_allows_local_post(NSEventTypeLeftMouseDown) &&
        !viewer_button_allows_local_post(NSEventTypeLeftMouseUp) &&
        viewer_button_allows_local_post(NSEventTypeApplicationDefined);
}

static void *test_button_window_unavailable(UnionWindowPlacement placement) {
    (void)placement;
    check(test_button_filter_active(), "reserve the posting filter before partial construction");
    return NULL;
}

static void *test_button_window_exception(UnionWindowPlacement placement) {
    (void)placement;
    check(test_button_filter_active(), "reserve the posting filter before a throwing construction");
    fault();
    return NULL;
}

static void viewer_button_filter_lifetime_test(void) {
    check(viewer_button_allows_local_post(NSEventTypeLeftMouseDown), "ordinary app posts pass before any lab owner");
    check(viewer_button_window_setup(NULL, test_button_window_unavailable) == NULL &&
          viewer_button_allows_local_post(NSEventTypeLeftMouseUp), "early setup failure restores ordinary posts");
    check(viewer_button_window_setup(NULL, test_button_window_exception) == NULL &&
          viewer_button_allows_local_post(NSEventTypeLeftMouseDown), "setup exception restores ordinary posts");
    for (unsigned failClose = 0; failClose < 2; ++failClose) { @autoreleasepool {
        void *raw = viewer_button_window_setup(NULL, test_button_window_factory);
        check(raw && test_button_filter_active(), "a retained lab owner keeps exactly both left edges blocked");
        __unsafe_unretained UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
        p.window = (id)[UnionTestWindow new];
        UnionProbeWindow *unrelated = [UnionProbeWindow new];
        unrelated.stream = YES;
        check(cleanup_window(unrelated) == 0 && test_button_filter_active(),
              "unrelated teardown cannot end the exact lab owner's filter");
        destroy_faults = failClose ? CloseFault : 0;
        int32_t status = union_window_destroy(raw);
        destroy_faults = 0;
        check(status == (failClose ? -2 : 0), "original lab close outcome is preserved");
        check(viewer_button_allows_local_post(NSEventTypeLeftMouseDown) &&
              viewer_button_allows_local_post(NSEventTypeLeftMouseUp),
              failClose ? "faulted lab teardown restores ordinary posts" : "normal lab teardown restores ordinary posts");
    }}
    check(NSApp == nil, "lifetime fixture leaves the real application uninitialized");
    printf("{\"viewer_button_filter_lifetime\":1,\"failures\":%u,\"ui_windows_created\":0}\n", failures);
}

typedef struct {
    unsigned calls, timelyCalls;
} ViewerButtonAckDeadline;

static bool viewer_button_ack_timely(const void *context) {
    ViewerButtonAckDeadline *deadline = (ViewerButtonAckDeadline *)context;
    return ++deadline->calls <= deadline->timelyCalls;
}

static void viewer_button_tests(BOOL traceChecks) {
    enum { Exact, ActivateOnly, Bare, ForeignWindow, WrongHit, WrongCallback,
           Dragged, ReleasedOutside, Duplicate, Reentrant, ResignThenRestore,
           MailboxThenRestore, PostDrainLoss, Detach, Closed, StaleAck, MismatchedUp, PostedUp, Cases,
           AckWrongEpoch = Cases, AckPending, AckDeadlineBeforePaint, DispatchException,
           AckDeadlineAfterPaint, AckMissingCue, AckMissingClick, AckIncompleteTap, TraceCases };
    for (unsigned kind = 0; kind < (traceChecks ? TraceCases : Cases); ++kind) { @autoreleasepool {
        void *raw = viewer_button_window_setup(NULL, test_button_window_factory);
        __unsafe_unretained UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
        FocusTestApp *app = [FocusTestApp new];
        FocusTestWindow *window = [FocusTestWindow new], *foreign = [FocusTestWindow new];
        ViewerButtonTestContent *view = [ViewerButtonTestContent new];
        view.window = (id)window;
        view.layer = [FocusTestPainting new];
        view.bounds = view.visibleRect = window.contentLayoutRect = NSMakeRect(0, 0, 100, 100);
        window.contentView = (id)view;
        window.visible = YES;
        window.keyWindow = app.active = kind != ActivateOnly;
        window.occlusionState = NSWindowOcclusionStateVisible;
        app.keyWindow = app.active ? (id)window : nil;
        p.window = (id)window;
        p.stream = YES;
        app.viewerOwner = p;
        check(attach_viewer_trial(p, (id)app, ViewerTapButton), "link button to existing viewer");
        ViewerButtonTestView *button = [[ViewerButtonTestView alloc] initWithFrame:NSZeroRect];
        ViewerButtonTestView *other = [[ViewerButtonTestView alloc] initWithFrame:NSZeroRect];
        button.testWindow = other.testWindow = (id)window;
        button.testSuperview = other.testSuperview = (id)view;
        button.trial = other.trial = p->viewerTrial;
        p->viewerTrial->button = button;
        view.target = kind == WrongHit ? other : button;
        ViewerClickEvent *down = viewer_click(kind == ForeignWindow ? (id)foreign : (id)window,
            NSEventTypeLeftMouseDown, NSMakePoint(20, 30));
        ViewerClickEvent *up = viewer_click((id)window, NSEventTypeLeftMouseUp,
            kind == ReleasedOutside ? NSMakePoint(70, 70) : NSMakePoint(20, 30));
        down.eventNumber = 41;
        up.eventNumber = kind == MismatchedUp ? 42 : 41;
        ViewerClickEvent *drag = viewer_click((id)window, NSEventTypeLeftMouseDragged, NSMakePoint(20, 30));
        __weak FocusTestApp *weakApp = app;
        __weak UnionProbeWindow *weakOwner = p;
        check(![button respondsToSelector:@selector(performClick:)] && !button.acceptsFirstResponder &&
              ![button acceptsFirstMouse:(id)down], "the control has no click action, key focus, or first-mouse activation");
        app.duringSend = ^(NSEvent *event) {
            if (kind == ActivateOnly && event == (id)down) {
                weakApp.active = window.keyWindow = YES;
                weakApp.keyWindow = (id)window;
            }
            if (event == (id)down) [(kind == WrongCallback ? other : button) mouseDown:event];
            if (event == (id)drag) [button mouseDragged:event];
            if (event != (id)up) return;
            [button mouseUp:event];
            switch (kind) {
                case Duplicate: [button mouseUp:event]; break;
                case Reentrant: {
                    uint32_t flags = UINT32_MAX, edge = UINT32_MAX, source = UINT32_MAX;
                    uint64_t epoch = UINT64_MAX;
                    check(union_window_trial_pump((__bridge void *)weakOwner, NULL, &flags, &epoch, &edge, &source) == -4 &&
                        !flags && !edge && !epoch && !source, "no recursive viewer dispatch or readiness");
                    break;
                }
                case ResignThenRestore:
                    window.keyWindow = NO;
                    [(id<NSWindowDelegate>)window.delegate windowDidResignKey:
                        [NSNotification notificationWithName:NSWindowDidResignKeyNotification object:window]];
                    window.keyWindow = YES;
                    break;
                case MailboxThenRestore:
                    weakApp.active = window.keyWindow = NO;
                    [NSNotificationCenter.defaultCenter postNotificationName:NSApplicationWillResignActiveNotification object:weakApp];
                    weakApp.active = window.keyWindow = YES;
                    break;
                case PostDrainLoss: {
                    focus_test_schedule_pool_disposal(^{ window.keyWindow = NO; });
                    break;
                }
                case Detach: button.testSuperview = nil; break;
                case DispatchException: fault(); break;
                case Closed:
                    [(id<NSWindowDelegate>)window.delegate windowWillClose:
                        [NSNotification notificationWithName:NSWindowWillCloseNotification object:window]];
                    break;
                default: break;
            }
        };
        uint32_t ready = UINT32_MAX;
        if (kind == Bare) {
            [button mouseDown:(id)down];
            [button mouseUp:(id)up];
        }
        FocusTestShiftTick tick = viewer_tick(p, app, NULL, kind == Bare ? @[] : @[down], &ready);
        check(!ready && !tick.edge && !(tick.flags & 7), "a press alone is never readiness");
        // Model the lab application's public postEvent: entry. If the policy
        // admits it, this otherwise identical release really enters the pump.
        const BOOL suppressPost = kind == PostedUp && !viewer_button_allows_local_post(up.type);
        if (kind == DispatchException) {
            app.pumpEvents = @[up];
            app.sent = [NSMutableArray array];
            app.dequeues = app.peeks = app.updates = 0;
            focus_pump_application = (id)app;
            check(union_window_trial_pump(raw, NULL, &tick.flags, &tick.epoch, &tick.edge, &ready) == -4 &&
                  !tick.flags && !tick.epoch && !tick.edge && !ready && app.dequeues == 1 &&
                  !app.peeks && !app.updates && [app.sent isEqualToArray:@[up]],
                  "dispatch exception keeps the original failure and no readiness");
            focus_pump_application = nil;
            [(id<NSWindowDelegate>)window.delegate windowWillClose:
                [NSNotification notificationWithName:NSWindowWillCloseNotification object:window]];
        } else {
            tick = viewer_tick(p, app, NULL,
                kind == Bare || suppressPost ? @[] : kind == Dragged ? @[drag, up] : @[up], &ready);
        }
        if (kind == MismatchedUp || kind == PostedUp) {
            check(!ready && !tick.edge && !tick.epoch &&
                  (kind == MismatchedUp ? tick.flags == FocusTickLost : tick.flags == 0),
                  kind == MismatchedUp ? "different mouse sequence cannot complete the button press" :
                  "a matching locally posted release cannot complete the button press");
            if (kind == PostedUp && suppressPost) {
                tick = viewer_tick(p, app, NULL, @[up], &ready);
                check(tick.flags == 7 && ready == ViewerTapButton,
                      "the matching normal queued release still completes the original press");
            }
        } else if (kind >= Cases && kind != DispatchException) {
            check(tick.flags == 7 && ready == ViewerTapButton, "trace fixture reaches original ACK guard");
            FocusTestPainting *paint = view.layer;
            const unsigned paints = paint.paints;
            const unsigned dequeues = app.dequeues, updates = app.updates;
            const BOOL paintBeforeExpiry = kind == AckDeadlineAfterPaint;
            const BOOL expectsPeek = kind != AckWrongEpoch && kind != AckMissingClick && kind != AckIncompleteTap;
            ViewerButtonAckDeadline deadline = { .timelyCalls = paintBeforeExpiry ? 1 : 0 };
            if (kind == AckPending) app.pending = @[@"unclassified pending event"];
            if (kind == AckMissingCue) { p->viewerTrial->cue = nil; view.layer = nil; }
            if (kind == AckMissingClick) p->viewerTrial->clicked = NO;
            if (kind == AckIncompleteTap) p->viewerTrial->tapStage = ViewerTapWaiting;
            focus_pump_application = (id)app;
            const int32_t result = union_window_trial_confirm(raw, tick.epoch + (kind == AckWrongEpoch),
                                                             viewer_button_ack_timely, &deadline);
            focus_pump_application = nil;
            check(result == FocusIneligible && !p->viewerTrial->acknowledged && app.peeks == expectsPeek &&
                  app.dequeues == dequeues && app.updates == updates && [app.sent isEqualToArray:@[up]],
                  "refused ACK does not expand authority, dispatch, or read a pending event type");
            check(paint.paints == paints + paintBeforeExpiry &&
                  deadline.calls == (paintBeforeExpiry ? 2u : kind == AckDeadlineBeforePaint ? 1u : 0u),
                  "refused ACK preserves cue and deadline short-circuit order");
        } else if (kind == Exact || kind == StaleAck) {
            check(tick.flags == 7 && ready == ViewerTapButton && !tick.edge,
                  "exact preowned dispatch produces one distinct button readiness with no physical sample");
            uint64_t epoch = tick.epoch;
            TapPromptTestLayer *label = [TapPromptTestLayer new];
            FocusTestPainting *paint = view.layer;
            const unsigned paints = paint.paints;
            __block BOOL blueAck = NO;
            if (kind == Exact) {
                p->viewerTrial->statusText = (id)label;
                (void)viewer_tick(p, app, NULL, @[], &ready);
                check([label.string isEqualToString:@"Click accepted — requesting Windows permission"],
                      "button progress distinguishes the local click from a sent tap");
                paint.onColor = ^(CGColorRef color) {
                    blueAck = color && CGColorEqualToColor(color, NSColor.systemBlueColor.CGColor);
                };
            }
            check(viewer_tap_confirm(p, app, epoch) == FocusAdmitted, "button uses the original native ACK gate");
            if (kind == Exact) {
                paint.onColor = nil;
                check(blueAck && paint.paints == paints + 1,
                      "button ACK is one neutral progress paint, not a green pass");
            }
            const uint64_t post = epoch + (kind == StaleAck);
            tick = viewer_tick(p, app, &post, @[], &ready);
            check(kind == StaleAck ? (tick.flags & FocusTickLost) && !ready :
                  tick.flags == 7 && tick.epoch == epoch && ready == ViewerTapButton && !tick.edge,
                  "post-ACK re-check uses the original epoch and exact readiness source");
            if (kind == Exact) {
                check([label.string isEqualToString:@"Permission granted — delivery not yet verified"],
                      "button ACK text never claims Windows received the tap");
                tick = viewer_tick(p, app, &epoch, @[], &ready);
                check(ready == ViewerTapButton && label.writes == 2 && paint.paints == paints + 1,
                      "steady button progress does not write or resample additional input");
            }
        } else if (kind != DispatchException) {
            check(!ready && !tick.edge && !(tick.flags & 7), "invalid button gesture cannot publish readiness");
            if (kind >= WrongCallback) {
                check(tick.flags & (FocusTickLost | FocusTickClosed), "an invalid in-flight gesture latches a veto");
            }
            window.keyWindow = YES;
            button.testSuperview = (id)view;
            tick = viewer_tick(p, app, NULL, @[], &ready);
            check(!ready && !tick.edge && !(tick.flags & 7), "restoring the exact window or widget cannot resurrect a gesture");
        }
        if (traceChecks) {
            // Numeric words intentionally assert the C ABI, not implementation enums.
            uint32_t words[8] = {0};
            check(union_window_trial_button_trace(raw, words, 8) == 0 && words[0] == 1 && words[1] == 2,
                  "valid retained lab owner exposes trace ABI v1/source 2");
            const unsigned upKind = NSEventTypeLeftMouseUp + 1;
            const unsigned downKind = NSEventTypeLeftMouseDown + 1;
            switch (kind) {
                case Exact: check(words[4] == 511 && !words[2] && !words[5], "complete trace includes intent and ACK"); break;
                case PostedUp: check(words[4] == 255 && !words[2], "real synthetic queue release publishes intent without ACK"); break;
                case Bare: check(words[4] == 1 && !words[2] && !words[5] && !words[6], "no press is a wait without a veto"); break;
                case ActivateOnly: check(!words[2] && words[6] == 1 && !words[7] && !(words[4] & 2),
                    "unowned press is a wait without reading its type"); break;
                case ForeignWindow: case WrongHit: check(!words[2] && words[6] == 2 && words[7] == downKind,
                    "ignored press gets a separate missed-button hint"); break;
                case WrongCallback: check(words[2] == 15 && words[3] == downKind && words[4] == 7,
                    "missing exact responder differs from an unadmitted release"); break;
                case MismatchedUp: {
                    check(words[2] == 12 && words[3] == upKind && words[4] == 31 && words[5] == FocusTickLost,
                          "mismatched release is seen but never admitted or dispatched");
                    [(id<NSWindowDelegate>)window.delegate windowWillClose:
                        [NSNotification notificationWithName:NSWindowWillCloseNotification object:window]];
                    check(union_window_trial_button_trace(raw, words, 8) == 0 && words[2] == 12 && words[3] == upKind &&
                          words[5] == (FocusTickLost | FocusTickClosed), "later close cannot replace the first veto");
                    break;
                }
                case Dragged: check(words[2] == 13 && words[3] == NSEventTypeLeftMouseDragged + 1, "unexpected edge veto"); break;
                case ReleasedOutside: check(words[2] == 10 && words[3] == upKind, "outside release veto"); break;
                case Duplicate: check(words[2] == 17 && words[3] == upKind, "duplicate callback veto"); break;
                case Reentrant: check(words[2] == 21 && words[3] == upKind, "reentrant pump veto"); break;
                case ResignThenRestore: check(words[2] == 5 && words[3] == upKind, "focus loss differs from idle/no press"); break;
                case MailboxThenRestore: check(words[2] == 8 && words[3] == upKind, "observed epoch loss veto"); break;
                case PostDrainLoss: check(words[2] == 4 && !words[3], "after-pool owner loss has no current event kind"); break;
                case Detach: check(words[2] == 1 && words[3] == upKind, "detached widget veto"); break;
                case Closed: check(words[2] == 3 && words[3] == upKind, "own-window close veto"); break;
                case StaleAck: case AckWrongEpoch: check(words[2] == 19 && !words[3], "stale ACK epoch veto"); break;
                case AckMissingClick: check(words[2] == 23, "ACK missing click or state has veto 23"); break;
                case AckIncompleteTap: check(words[2] == 24, "ACK incomplete tap has veto 24"); break;
                case AckPending: check(words[2] == 25, "ACK pending AppKit event has veto 25"); break;
                case AckMissingCue: check(words[2] == 26, "ACK missing cue or color has veto 26"); break;
                case AckDeadlineBeforePaint: check(words[2] == 27, "ACK deadline before paint has veto 27"); break;
                case AckDeadlineAfterPaint: check(words[2] == 28, "ACK deadline after paint has veto 28"); break;
                case DispatchException: check(words[2] == 20 && words[3] == upKind && words[4] == 127 &&
                    words[5] == (FocusTickClosed | FocusTickLost), "dispatch exception stays first after later close"); break;
            }
            if (kind >= Cases && kind != DispatchException) {
                check(!words[3] && words[4] == 255 && words[5] == FocusTickLost,
                      "refused ACK preserves the intent milestone and lost flag without an invented event kind");
            }
            if (kind == Exact) {
                check(union_window_trial_button_trace(raw, NULL, 8) < 0 &&
                      union_window_trial_button_trace(raw, words, 7) < 0 &&
                      union_window_trial_button_trace(raw, words, 9) < 0 &&
                      union_window_trial_button_trace((__bridge void *)window, words, 8) < 0 && words[0] == 1,
                      "trace rejects invalid buffers and any non-exact owner without writing");
            }
        }
        app.duringSend = nil;
        check(union_window_destroy(raw) == 0 && !window.delegate && !button.trial && !button.superview,
              "teardown disarms and detaches the original button with its viewer");
        if (traceChecks) {
            uint32_t words[8] = {0};
            check(union_window_trial_button_trace(raw, words, 8) < 0 && !words[0], "destroyed raw owner is unavailable");
        }
        [button mouseUp:(id)up];
        // Give NSView's own destructor real nil, not the fake hierarchy.
        button.testWindow = other.testWindow = nil;
        other.testSuperview = nil;
        printf("{\"viewer_button_case\":%u}\n", kind);
    }}
    viewer_button_rejects_physical_test();
    check(NSApp == nil, "button doubles did not initialize AppKit or create a window");
    printf("{\"viewer_button_doubles\":%u,\"failures\":%u,\"ui_windows_created\":0}\n",
           traceChecks ? TraceCases : Cases, failures);
}

// Implements only properties documented for the already-dequeued SystemDefined
// event. In particular, this is not a mouse event and has no eventNumber.
@interface ViewerAuxButtonEvent : NSObject
@property (weak) NSWindow *window;
@property NSEventSubtype subtype;
@property NSInteger data1, currentMask;
@property unsigned data2Reads;
@property BOOL throwOnData2;
@property(copy) void (^duringData2)(void);
@end
@implementation ViewerAuxButtonEvent
- (NSEventType)type { return NSEventTypeSystemDefined; }
- (NSInteger)data2 {
    ++_data2Reads;
    if (_throwOnData2) fault();
    if (_duringData2) _duringData2();
    return _currentMask;
}
@end

static void viewer_button_aux_tests(BOOL verbose) {
    enum { Normal, SameTick, AcrossIdle, BeforePress, WrongNumber, WrongHit, Modifiers,
           ForeignUp, NoUpCallback, PostDispatchHit, PostDrain, DuplicateAux, WrongSubtype,
           MixedMask, CurrentNonzero, HighMask, ForeignAux, InterveningMove, FocusRestored,
           GetterException, LateSameTick, AfterClick, Budget, NoDownCallback, Cases };
    const char *const names[Cases] = {
        "normal", "same-tick", "across-idle", "before-press", "wrong-number", "wrong-hit", "modifiers",
        "foreign-up", "no-up-callback", "post-dispatch-hit", "post-drain", "duplicate-aux", "wrong-subtype",
        "mixed-mask", "current-nonzero", "high-mask", "foreign-aux", "intervening-move", "focus-restored",
        "getter-exception", "late-same-tick", "after-click", "budget", "no-down-callback",
    };
    for (unsigned kind = 0; kind < Cases; ++kind) { @autoreleasepool {
        void *raw = viewer_button_window_setup(NULL, test_button_window_factory);
        __unsafe_unretained UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
        FocusTestApp *app = [FocusTestApp new];
        FocusTestWindow *window = [FocusTestWindow new], *foreign = [FocusTestWindow new];
        ViewerButtonTestContent *view = [ViewerButtonTestContent new];
        view.window = (id)window;
        view.layer = [FocusTestPainting new];
        view.bounds = view.visibleRect = window.contentLayoutRect = NSMakeRect(0, 0, 100, 100);
        window.contentView = (id)view;
        window.visible = YES;
        window.occlusionState = NSWindowOcclusionStateVisible;
        p.window = (id)window;
        app.viewerOwner = p;
        check(attach_viewer_trial(p, (id)app, ViewerTapButton), "attach aux fixture to the exact button-mode viewer");
        ViewerButtonTestView *button = [[ViewerButtonTestView alloc] initWithFrame:NSZeroRect];
        button.testWindow = (id)window;
        button.testSuperview = (id)view;
        button.trial = p->viewerTrial;
        p->viewerTrial->button = button;
        view.target = button;

        const NSPoint hit = NSMakePoint(20, 30);
        ViewerClickEvent *down = viewer_click((id)window, NSEventTypeLeftMouseDown, hit);
        ViewerClickEvent *up = viewer_click(kind == ForeignUp ? (id)foreign : (id)window, NSEventTypeLeftMouseUp,
                                           kind == WrongHit ? NSMakePoint(70, 70) : hit);
        ViewerClickEvent *move = viewer_click((id)window, NSEventTypeMouseMoved, hit);
        down.eventNumber = 41;
        up.eventNumber = kind == WrongNumber ? 42 : 41;
        if (kind == Modifiers) up.modifierFlags = NSEventModifierFlagShift;
        ViewerAuxButtonEvent *aux = [ViewerAuxButtonEvent new];
        aux.window = kind == AcrossIdle ? (id)window : kind == ForeignAux ? (id)foreign : nil;
        aux.subtype = kind == WrongSubtype ? NX_SUBTYPE_AUX_CONTROL_BUTTONS : NX_SUBTYPE_AUX_MOUSE_BUTTONS;
        aux.data1 = kind == MixedMask ? 3 : kind == HighMask ? (INT64_C(1) << 32) | 1 : 1;
        aux.currentMask = kind == CurrentNonzero ? 2 : 0;
        aux.throwOnData2 = kind == GetterException;
        ViewerAuxButtonEvent *duplicate = [ViewerAuxButtonEvent new];
        duplicate.subtype = NX_SUBTYPE_AUX_MOUSE_BUTTONS;
        duplicate.data1 = 1;
        __weak FocusTestApp *weakApp = app;
        __block unsigned auxDispatches = 0;
        app.duringSend = ^(NSEvent *event) {
            if (event == (id)down && kind != NoDownCallback) [button mouseDown:event];
            if (event == (id)up) {
                if (kind != NoUpCallback) [button mouseUp:event];
                if (kind == PostDispatchHit) view.target = nil;
                if (kind == PostDrain) focus_test_schedule_pool_disposal(^{ window.keyWindow = NO; });
            }
            if (event == (id)aux || event == (id)duplicate) {
                ++auxDispatches;
                __unsafe_unretained UnionViewerTrial *trial = button.trial;
                const uint32_t before = trial->buttonTrace.observed;
                check(!trial->buttonEvent, "aux dispatch must not arm a button responder callback");
                [button mouseUp:event]; // Even a confused responder is not offered an authorized edge.
                check(before == trial->buttonTrace.observed, "aux cannot credit a release callback");
                if (kind != BeforePress) {
                    check(trial->buttonEventNumber == 41, "aux dispatch does not replace the admitted press number");
                }
                if (kind != LateSameTick && kind != AfterClick) {
                    check(!trial->clicked && !trial->acknowledged && trial->tapStage == ViewerTapWaiting,
                          "aux dispatch cannot complete a click, tap, or ACK");
                }
                if (kind == FocusRestored) {
                    weakApp.active = window.keyWindow = NO;
                    [NSNotificationCenter.defaultCenter postNotificationName:NSApplicationWillResignActiveNotification object:weakApp];
                    weakApp.active = window.keyWindow = YES;
                }
            }
        };

        // Match the historical wait followed by a preowned Down and the exact
        // observed aux shape. Later events below are hypotheses, not a replay.
        uint32_t ready, prefix[8] = {0};
        FocusTestShiftTick tick = viewer_tick(p, app, NULL, @[], &ready);
        check(!tick.flags && !tick.edge && !tick.epoch && !ready, "unowned wait cannot publish button intent");
        window.keyWindow = app.active = YES;
        app.keyWindow = (id)window;
        uint32_t prefixFlags = 0;
        switch (kind) {
            case Normal:
                tick = viewer_tick(p, app, NULL, @[down, up], &ready);
                break;
            case AcrossIdle:
                tick = viewer_tick(p, app, NULL, @[down, aux], &ready);
                prefixFlags = tick.flags;
                check(union_window_trial_button_trace(raw, prefix, 8) == 0 && prefix[4] == 15 &&
                      !tick.edge && !tick.epoch && !ready, "the exact prefix dispatches only the press; no readiness");
                for (unsigned turn = 0; turn < 2; ++turn) {
                    tick = viewer_tick(p, app, NULL, @[], &ready);
                    prefixFlags |= tick.flags;
                    check(!tick.edge && !tick.epoch && !ready, "idle turns are not an ordinary release");
                }
                tick = viewer_tick(p, app, NULL, @[up], &ready);
                break;
            case BeforePress:
                tick = viewer_tick(p, app, NULL, @[aux, down, up], &ready);
                break;
            case DuplicateAux:
                tick = viewer_tick(p, app, NULL, @[down, aux, duplicate, up], &ready);
                break;
            case InterveningMove:
                tick = viewer_tick(p, app, NULL, @[down, aux, move, up], &ready);
                break;
            case LateSameTick:
                tick = viewer_tick(p, app, NULL, @[down, up, aux], &ready);
                break;
            case AfterClick:
                tick = viewer_tick(p, app, NULL, @[down, up], &ready);
                check(tick.flags == 7 && ready == ViewerTapButton, "late-event control has already published ordinary intent");
                tick = viewer_tick(p, app, NULL, @[aux], &ready);
                break;
            case Budget: {
                NSMutableArray *events = [NSMutableArray array];
                for (unsigned i = 0; i < 30; ++i) [events addObject:move];
                [events addObjectsFromArray:@[down, aux]];
                app.sent = [NSMutableArray array];
                app.pumpEvents = [events arrayByAddingObject:up];
                app.dequeues = app.peeks = app.updates = 0;
                focus_runloop_turns = focus_transaction_flushes = 0;
                focus_pump_application = (id)app;
                check(union_window_trial_pump(raw, NULL, &tick.flags, &tick.epoch, &tick.edge, &ready) == 0 &&
                      app.dequeues == 32 && !app.peeks && app.updates == 1 && focus_runloop_turns == 1 &&
                      focus_transaction_flushes == 1 && [app.sent isEqualToArray:events],
                      "the original 32 dispatch budget stops before the queued Up, with no peek or extra pump");
                focus_pump_application = nil;
                break;
            }
            default:
                tick = viewer_tick(p, app, NULL, @[down, aux, up], &ready);
                break;
        }
        const BOOL completed = tick.flags == 7 && tick.epoch == p->viewerTrial->click.epoch &&
            !tick.edge && ready == ViewerTapButton && !prefixFlags;
        if (kind <= BeforePress) {
            check(completed, kind == SameTick ? "same-tick adjacent Up completes after the exact aux prefix" :
                  kind == AcrossIdle ? "next dequeued Up completes after the exact aux prefix and idle turns" :
                  "ordinary gesture still completes if aux is absent or before the press");
        } else {
            check(tick.flags == FocusTickLost && !tick.epoch && !tick.edge && !ready,
                  "invalid, late, blocked, or incomplete gesture cannot publish readiness");
        }
        uint32_t words[8] = {0};
        check(union_window_trial_button_trace(raw, words, 8) == 0 && words[0] == 1 && words[1] == 2 &&
              words[6] == 1 && words[7] == 0, "preserve ABI and historical preownership wait");
        check(auxDispatches == (kind == Normal ? 0u : kind == DuplicateAux ? 2u : 1u),
              "aux dispatch parity including malformed and throwing getters");
        if (kind == Normal || kind == BeforePress || kind == WrongSubtype || kind == LateSameTick ||
                kind == AfterClick || kind == NoDownCallback) {
            check(!aux.data2Reads, "do not inspect masks outside the eligible subtype and in-flight press");
        }
        check(!duplicate.data2Reads, "a second aux never gets a new exception to the veto");
        if (verbose) {
            printf("{\"aux_case\":\"%s\",\"trace\":[%u,%u,%u,%u,%u,%u,%u,%u],\"ready\":%u,"
                   "\"prefix_veto\":%u,\"prefix_flags\":%u,\"aux_dispatches\":%u,\"data2_reads\":%u}\n",
                   names[kind], words[0], words[1], words[2], words[3], words[4], words[5], words[6], words[7],
                   ready, prefix[2], prefixFlags, auxDispatches, aux.data2Reads);
        }
        app.duringSend = nil;
        check(union_window_destroy(raw) == 0 && !window.delegate && !button.trial && !button.superview,
              "aux fixture tears down the original owner and widget");
        button.testWindow = nil;
    }}
    check(NSApp == nil, "aux doubles do not initialize NSApplication or open a window");
    if (verbose) printf("{\"viewer_button_aux_doubles\":%u,\"failures\":%u,\"ui_windows_created\":0}\n", Cases, failures);
}

static void viewer_physical_aux_tests(BOOL verbose) {
    enum { SameTurn, SplitAcrossIdle, Plain, AcrossIdleWithoutUp, AuxAlone, EarlyShift, Duplicate,
           MoveBeforeUp, WrongSubtype, MixedMask, HighMask, HighCurrent, ForeignAux, GetterFault,
           WrongNumber, WrongHit, DoubleClick, ShiftAtUp, ForeignUp, LateAux, ViewLoss, EpochLoss,
           PoolLoss, PressureUpNext, PressureWhilePending, ReentrantDown, ReentrantAux, ReentrantUp,
           ReentrantAuxGetter, ReentrantAncestor,
           Cases };
    const char *const names[Cases] = {
        "same-turn", "split-across-idle", "plain", "across-idle-without-up", "aux-alone", "early-shift",
        "duplicate", "move-before-up", "wrong-subtype", "mixed-mask", "high-mask", "high-current",
        "foreign-aux", "getter-fault", "wrong-number", "wrong-hit", "double-click", "shift-at-up",
        "foreign-up", "late-aux", "view-loss", "epoch-loss", "pool-loss", "pressure-up-next",
        "pressure-while-pending", "reentrant-down", "reentrant-aux", "reentrant-up",
        "reentrant-aux-getter", "reentrant-ancestor",
    };
    for (unsigned kind = 0; kind < Cases; ++kind) { @autoreleasepool {
        const unsigned before = failures;
        UnionProbeWindow *p = [UnionProbeWindow new];
        FocusTestApp *app = [FocusTestApp new];
        FocusTestWindow *window = [FocusTestWindow new], *foreign = [FocusTestWindow new];
        FocusTestContent *view = [FocusTestContent new];
        FocusTestPainting *paint = [FocusTestPainting new];
        view.window = (id)window;
        view.layer = paint;
        view.bounds = view.visibleRect = window.contentLayoutRect = NSMakeRect(0, 0, 100, 100);
        window.contentView = (id)view;
        window.visible = window.keyWindow = app.active = YES;
        window.occlusionState = NSWindowOcclusionStateVisible;
        app.keyWindow = (id)window;
        p.stream = YES;
        p.window = (id)window;
        app.viewerOwner = p;
        check(attach_viewer_trial(p, (id)app, ViewerTapPhysical), "attach the exact physical viewer");
        UnionFocusStamp stamp = {0};
        check(focus_transition_stamp(p->viewerTrial->transitions, &stamp), "record the original viewer epoch");

        const NSPoint hit = NSMakePoint(20, 30);
        ViewerClickEvent *down = viewer_click((id)window, NSEventTypeLeftMouseDown, hit);
        ViewerClickEvent *up = viewer_click(kind == ForeignUp ? (id)foreign : (id)window,
                                           NSEventTypeLeftMouseUp, kind == WrongHit ? NSMakePoint(100, 100) : hit);
        down.eventNumber = 41;
        up.eventNumber = kind == WrongNumber ? 42 : 41;
        up.clickCount = kind == DoubleClick ? 2 : 1;
        if (kind == ShiftAtUp) up.modifierFlags = NSEventModifierFlagShift | test_right_shift_bit;
        FocusTestEvent *leftDown = focus_test_shift((id)window, NSEventModifierFlagShift | test_left_shift_bit);
        FocusTestEvent *leftUp = focus_test_shift((id)window, 0);
        ViewerAuxButtonEvent *aux = [ViewerAuxButtonEvent new];
        aux.window = kind == SplitAcrossIdle ? (id)window : kind == ForeignAux ? (id)foreign : nil;
        aux.subtype = kind == WrongSubtype ? NX_SUBTYPE_AUX_CONTROL_BUTTONS : NX_SUBTYPE_AUX_MOUSE_BUTTONS;
        aux.data1 = kind == MixedMask ? 3 : kind == HighMask ? (INT64_C(1) << 32) | 1 : 1;
        aux.currentMask = kind == HighCurrent ? INT64_C(1) << 32 : 0;
        aux.throwOnData2 = kind == GetterFault;

        ViewerClickEvent *beforeDown = viewer_click((id)window, NSEventTypeMouseMoved, hit);
        __weak FocusTestApp *weakApp = app;
        __weak UnionProbeWindow *weakOwner = p;
        __block unsigned nested = 0, drained = 0, ancestorEntries = 0, getterEntries = 0;
        if (kind == ReentrantAuxGetter || kind == ReentrantAncestor) aux.duringData2 = ^{
            ++getterEntries;
            FocusTestShiftTick inner = {UINT32_MAX, UINT32_MAX, UINT64_MAX};
            uint32_t innerReady = UINT32_MAX;
            const unsigned dequeues = weakApp.dequeues;
            int32_t status = union_window_trial_pump((__bridge void *)weakOwner, NULL, &inner.flags,
                                                     &inner.epoch, &inner.edge, &innerReady);
            if (status != -4 || inner.flags || inner.epoch || inner.edge || innerReady || weakApp.dequeues != dequeues)
                fprintf(stderr, "physical aux getter reentry: status=%d flags=%u ready=%u dequeues=%u\n",
                        status, inner.flags, innerReady, weakApp.dequeues - dequeues);
            check(status == -4 && !inner.flags && !inner.epoch && !inner.edge && !innerReady &&
                  weakApp.dequeues == dequeues, "aux getter reentry cannot dequeue or publish physical readiness");
        };
        app.duringSend = ^(NSEvent *event) {
            if (event == (id)beforeDown && kind == ReentrantAncestor) {
                ++ancestorEntries;
                FocusTestApp *ownerApp = weakApp;
                NSArray *saved = ownerApp.pumpEvents;
                // Model Down followed by an empty observation inside the nested turn,
                // then arrival of Aux and its successors as the ancestor resumes.
                ownerApp.pumpEvents = [saved subarrayWithRange:NSMakeRange(0, 2)];
                const unsigned dequeues = ownerApp.dequeues;
                FocusTestShiftTick inner = {UINT32_MAX, UINT32_MAX, UINT64_MAX};
                uint32_t innerReady = UINT32_MAX;
                int32_t status = union_window_trial_pump((__bridge void *)weakOwner, NULL, &inner.flags,
                                                         &inner.epoch, &inner.edge, &innerReady);
                check(status == -4 && !inner.flags && !inner.epoch && !inner.edge && !innerReady &&
                      ownerApp.dequeues == dequeues, "reentry before Down cannot inherit or release an ancestor pump");
                ownerApp.pumpEvents = saved;
                ownerApp.dequeues = (unsigned)ownerApp.sent.count;
            }
            if (event == (id)aux && kind == EpochLoss) {
                [NSNotificationCenter.defaultCenter postNotificationName:NSApplicationWillResignActiveNotification
                                                                  object:weakApp]; // App still looks active/key.
            }
            if (event == (id)aux && kind == ViewLoss) window.contentView = (id)[FocusTestContent new];
            if (event == (id)up && kind == PoolLoss) focus_test_schedule_pool_disposal(^{
                ++drained;
                window.keyWindow = NO;
            });
            if ((kind == ReentrantDown && event == (id)down) ||
                (kind == ReentrantAux && event == (id)aux) || (kind == ReentrantUp && event == (id)up)) {
                ++nested;
                FocusTestShiftTick inner = {UINT32_MAX, UINT32_MAX, UINT64_MAX};
                uint32_t innerReady = UINT32_MAX;
                const unsigned dequeues = weakApp.dequeues;
                int32_t status = union_window_trial_pump((__bridge void *)weakOwner, NULL, &inner.flags,
                                                         &inner.epoch, &inner.edge, &innerReady);
                check(status == -4 && !inner.flags && !inner.epoch && !inner.edge && !innerReady &&
                      weakApp.dequeues == dequeues, "nested pump cannot drain or publish an in-flight physical click");
            }
        };

        uint32_t ready = UINT32_MAX;
        NSArray *events = @[down, aux, up];
        if (kind == Plain || kind == ReentrantDown) events = @[down, up];
        if (kind == SplitAcrossIdle || kind == AcrossIdleWithoutUp || kind == ReentrantAux || kind == ReentrantUp) {
            FocusTestShiftTick press = viewer_tick(p, app, NULL, @[down], &ready);
            check(!press.flags && !press.epoch && !press.edge && !ready,
                  "ordinary Down leaves a provisional press, not click authority");
            if (kind != ReentrantAux) {
                FocusTestShiftTick prefix = viewer_tick(p, app, NULL, @[aux], &ready);
                check(!prefix.flags && !prefix.epoch && !prefix.edge && !ready &&
                      !p->viewerTrial->clicked && !p->viewerTrial->acknowledged &&
                      p->viewerTrial->tapStage == ViewerTapWaiting,
                      "exact auxiliary report defers veto without click, tap, or ACK authority");
                for (unsigned i = 0; i < 2; ++i) {
                    FocusTestShiftTick idle = viewer_tick(p, app, NULL, @[], &ready);
                    check(!idle.flags && !idle.epoch && !idle.edge && !ready,
                          "idle turns neither consume the adjacency requirement nor credit a release");
                }
            }
            events = kind == AcrossIdleWithoutUp ? @[] : kind == ReentrantAux ? @[aux, up] : @[up];
        } else if (kind == AuxAlone) events = @[aux];
        else if (kind == EarlyShift) events = @[down, aux, leftDown, up, leftUp];
        else if (kind == Duplicate) events = @[down, aux, aux, up];
        else if (kind == MoveBeforeUp)
            events = @[down, aux, viewer_click((id)window, NSEventTypeMouseMoved, hit), up];
        else if (kind == ReentrantAncestor)
            events = @[beforeDown, down, aux, viewer_click((id)window, NSEventTypeMouseMoved, hit), up, leftDown, leftUp];
        else if (kind == LateAux) events = @[down, up, aux];
        else if (kind == PoolLoss) events = @[down, aux, up, leftDown, leftUp];
        else if (kind == PressureUpNext || kind == PressureWhilePending) {
            down.association = up.association = NSEventMaskPressure;
            up.timestamp = 23;
            ViewerPressureEvent *stage = viewer_pressure((id)window, 1, 22);
            ViewerPressureEvent *release = viewer_pressure((id)window, 0, 23);
            events = kind == PressureUpNext ? @[down, stage, release, aux, up] : @[down, aux, stage, up];
        }

        FocusTestShiftTick click = viewer_tick(p, app, NULL, events, &ready);
        const uint32_t clickFlags = click.flags;
        check(!click.edge && !ready && paint.paints == 1, "before both real Shift edges, no sample, intent, or ACK paint");
        int32_t confirm;
        if (kind <= Plain) {
            check(click.flags == 7 && click.epoch == stamp.epoch && !leftDown.keyReads && !leftUp.keyReads,
                  "matching real Up publishes only the original click epoch and flags=7");
            FocusTestShiftTick half = viewer_tick(p, app, NULL, @[leftDown], &ready);
            check(half.flags == 7 && half.epoch == stamp.epoch && !half.edge && !ready &&
                  leftDown.keyReads == 1 && !leftUp.keyReads && paint.paints == 1,
                  "real Left Shift Down alone preserves the click but does not approve input");
            FocusTestShiftTick full = viewer_tick(p, app, NULL, @[leftUp], &ready);
            check(full.flags == 7 && full.epoch == stamp.epoch && !full.edge && ready == ViewerTapPhysical &&
                  leftDown.keyReads == 1 && leftUp.keyReads == 1 && paint.paints == 1,
                  "only the exact physical Left Shift pair publishes local intent, not an ACK");
            confirm = viewer_tap_confirm(p, app, stamp.epoch);
            check(confirm == FocusAdmitted && paint.paints == 2 && app.peeks == 1,
                  "the original matching ACK is a separate gated effect after the full pair");
        } else {
            const BOOL incomplete = kind == AuxAlone || kind == AcrossIdleWithoutUp;
            check(!click.epoch && (incomplete ? !click.flags : click.flags == FocusTickLost),
                  "missing Up stays provisional; invalid known sequences latch loss before publication");
            check(kind == PoolLoss ? drained == 1 && leftDown.keyReads == 1 && leftUp.keyReads == 1 :
                  !leftDown.keyReads && !leftUp.keyReads,
                  "invalid candidates do not read Shift; pool loss cancels even an observed pair");
            window.keyWindow = YES;
            window.contentView = (id)view;
            app.duringSend = nil;
            confirm = viewer_tap_confirm(p, app, stamp.epoch);
            check(confirm == FocusIneligible && !app.peeks && paint.paints == 1,
                  "incomplete or rejected gesture cannot confirm ACK or read the pending queue");
            FocusTestEvent *freshDown = focus_test_shift((id)window, NSEventModifierFlagShift | test_left_shift_bit);
            FocusTestEvent *freshUp = focus_test_shift((id)window, 0);
            FocusTestShiftTick later = viewer_tick(p, app, NULL, @[up, freshDown, freshUp], &ready);
            check(later.flags == FocusTickLost && !later.epoch && !later.edge && !ready &&
                  !freshDown.keyReads && !freshUp.keyReads,
                  "restored owner and later correct-looking Up and keys cannot clear the veto");
        }
        if (kind == SameTurn || kind == SplitAcrossIdle || kind == GetterFault ||
            kind == AcrossIdleWithoutUp || kind == Duplicate)
            check(aux.data2Reads == 1, "eligible classifier reaches data2 exactly once including fault and duplicate");
        if (kind == AuxAlone || kind == WrongSubtype || kind == MixedMask || kind == HighMask ||
            kind == PressureUpNext || kind == LateAux)
            check(!aux.data2Reads, "wrong phase, pressure ordering, subtype, or data1 short-circuits payload reads");
        check(nested == (kind >= ReentrantDown && kind <= ReentrantUp ? 1 : 0),
              "reentrant witness ran at the intended dispatch");
        check(ancestorEntries == (kind == ReentrantAncestor ? 1 : 0) &&
              getterEntries == (kind == ReentrantAuxGetter ? 1 : 0),
              "pre-Down loss suppresses the Aux getter; ordinary getter reentry is separately exercised");
        app.duringSend = nil;
        aux.duringData2 = nil;
        check(cleanup_window(p) == 0 && !window.delegate && !p->viewerTrial, "physical aux fixture cleans its original owner");
        if (verbose) printf("{\"physical_aux_case\":\"%s\",\"click_flags\":%u,\"confirm\":%d,\"failures\":%u}\n",
                            names[kind], clickFlags, confirm, failures - before);
    }}
    check(NSApp == nil, "physical aux doubles do not initialize NSApplication or open a window");
    printf("{\"viewer_physical_aux_doubles\":%u,\"failures\":%u,\"ui_windows_created\":0}\n", Cases, failures);
}

#include "keyboard.inc"
#include "image_input.inc"
#include "sharp_pass.inc"

int main(int argc, char **argv) {
    @autoreleasepool {
        check([NSThread isMainThread], "test runs on main thread");
        if (argc == 2 && !strcmp(argv[1], "--metal-only")) {
            test_sharp_pass();
            check(NSApp == nil, "offscreen Metal tests never initialize NSApplication");
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--desktop-pause-only")) {
            test_desktop_pause();
            check(NSApp == nil, "desktop pause tests never initialize NSApplication");
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--display-only")) {
            test_display_modes();
            check(NSApp == nil, "display tests never initialize NSApplication");
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--viewer-physical-aux-up-only")) {
            viewer_physical_aux_tests(YES);
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--viewer-button-aux-up-only")) {
            viewer_button_aux_tests(YES);
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--viewer-button-lifetime-only")) {
            viewer_button_filter_lifetime_test();
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--viewer-button-trace-only")) {
            viewer_button_tests(YES);
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--viewer-button-only")) {
            viewer_button_tests(NO);
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--viewer-button-source-only")) {
            viewer_button_rejects_physical_test();
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--viewer-tap-prompt-only")) {
            viewer_tap_prompt_tests();
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--viewer-shift-only")) {
            viewer_shift_tests();
            viewer_tap_tests();
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--local-escape-only")) {
            focus_local_escape_tests();
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--pointer-motion-only")) {
            focus_pointer_motion_tests();
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--click-admission-only")) {
            test_focus_click_admission();
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--pointer-clean-leave-only")) {
            test_focus_motion_clean_leave();
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--pointer-unarmed-leave-only")) {
            test_focus_motion_leave_veto(YES);
            check(NSApp == nil, "unarmed leave doubles did not initialize NSApplication");
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        if (argc == 2 && !strcmp(argv[1], "--left-shift-only")) {
            focus_shift_tests();
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        focus_order_tests();
        if (argc == 2 && !strcmp(argv[1], "--focus-order-only")) {
            check(NSApp == nil, "focus doubles did not initialize NSApplication");
            return failures ? EXIT_FAILURE : EXIT_SUCCESS;
        }
        viewer_button_tests(NO);
        focus_local_escape_tests();
        focus_pointer_motion_tests();
        focus_shift_tests();
        CMTime fixtureDuration = CMTimeMake(1, 30);
        test_enqueue(YES, NO, YES, NO, fixtureDuration);
        test_enqueue(NO, YES, YES, NO, fixtureDuration);
        test_enqueue(NO, NO, YES, NO, fixtureDuration);
        test_enqueue(NO, NO, NO, NO, fixtureDuration);
        test_enqueue(NO, NO, YES, YES, CMTimeMake(33333, 1000000));
        test_enqueue(NO, NO, YES, YES, CMTimeMake(16667, 1000000));
        test_destroy(0);
        test_destroy(FlushFault);
        test_destroy(DetachFault);
        test_destroy(OrderOutFault);
        test_destroy(CloseFault);
        test_destroy(FlushFault | DetachFault | OrderOutFault | CloseFault);
        test_stream_removal(NO, NO);
        test_stream_removal(YES, NO);
        test_stream_removal(NO, YES);
        test_decoder_bridge(noErr, NO);
        test_decoder_bridge(-9, NO);
        test_decoder_bridge(noErr, YES);
        test_union_keyboard();
        test_image_input();
        test_display_modes();
        test_interrupted_decoder_bridge();
        border_toggle_preserves_content_rect();
        test_fitted_chrome();
        test_live_menu_lifetime(NO);
        test_live_menu_lifetime(YES);
        test_viewer_quit(NO);
        test_viewer_quit(YES);
        test_live_chrome_faults();
        viewer_button_aux_tests(NO);
        viewer_physical_aux_tests(NO);
        check(NSApp == nil, "fault cases did not initialize NSApplication");
    }
    printf("{\"native_exception_cases\":10,\"stream_removal_cases\":3,\"decoder_bridge_fault_cases\":4,"
           "\"live_chrome_cases\":6,\"failures\":%u,\"ui_windows_created\":0}\n", failures);
    return failures ? EXIT_FAILURE : EXIT_SUCCESS;
}