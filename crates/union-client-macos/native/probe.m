// All Objective-C selectors are compiler-checked against the installed SDK.
// Provisional offline bridge; replace with objc2 once dependencies are authorized.
#import <AppKit/AppKit.h>
#import <AVFoundation/AVFoundation.h>
#import <Carbon/Carbon.h>
#import <IOKit/hidsystem/IOLLEvent.h>
#import <QuartzCore/QuartzCore.h>
#import <VideoToolbox/VideoToolbox.h>
#include <CommonCrypto/CommonDigest.h>
#include <math.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdlib.h>

typedef void (*UnionOutput)(void *, int32_t, uint32_t, void *, int64_t, int32_t);
// Keep the raw VTDecodeInfoFlags ABI in sync with native.rs.
_Static_assert(kVTDecodeInfo_Asynchronous == (1U << 0), "decode asynchronous flag changed");
_Static_assert(kVTDecodeInfo_FrameDropped == (1U << 1), "decode dropped flag changed");
_Static_assert(kVTDecodeInfo_FrameInterrupted == (1U << 4), "decode interrupted flag changed");
typedef struct {
    VTDecompressionSessionRef session;
    CMVideoFormatDescriptionRef format;
    UnionOutput output;
    void *context;
    uint32_t width, height; // Nonzero only for the checked streaming path.
} UnionDecoder;

static void output_callback(void *context, void *source, OSStatus status,
                            VTDecodeInfoFlags flags, CVImageBufferRef image,
                            CMTime pts, CMTime duration) {
    (void)source; (void)duration;
    UnionDecoder *d = context;
    if (status == noErr && !(flags & (kVTDecodeInfo_FrameDropped | kVTDecodeInfo_FrameInterrupted))
        && image && d->width != 0) {
        if (CFGetTypeID(image) != CVPixelBufferGetTypeID() ||
            CVPixelBufferGetPixelFormatType(image) != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
            CVPixelBufferGetPlaneCount(image) != 2 || !CVPixelBufferGetIOSurface(image)) {
            status = -2; // The requested Metal-compatible video-range NV12 was not delivered.
        } else {
            CGRect aperture = CVImageBufferGetCleanRect(image);
            size_t w = CVPixelBufferGetWidthOfPlane(image, 0), h = CVPixelBufferGetHeightOfPlane(image, 0);
            if (aperture.size.width != d->width || aperture.size.height != d->height ||
                !CGRectContainsRect(CGRectMake(0, 0, w, h), aperture) ||
                CVPixelBufferGetWidthOfPlane(image, 1) != w / 2 ||
                CVPixelBufferGetHeightOfPlane(image, 1) != h / 2) status = -2;
        }
    }
    // Borrowed image: Rust must retain before this callback returns.
    d->output(d->context, status, flags, image, pts.value,
              CMTIME_IS_NUMERIC(pts) && pts.epoch == 0 ? pts.timescale : 0);
}

static OSStatus release_decoder(UnionDecoder *d, int32_t *invalidated) {
    OSStatus status = noErr;
    // Both callback contexts stay live through drain and invalidation, even
    // if the wait fails. Invalidation is the deterministic VT teardown.
    @try { @autoreleasepool {
        @try {
            if (d->session) {
                @try {
                    status = VTDecompressionSessionWaitForAsynchronousFrames(d->session);
                } @finally {
                    VTDecompressionSessionInvalidate(d->session);
                    if (invalidated) *invalidated = 1;
                }
            }
        } @finally {
            if (d->session) CFRelease(d->session);
            if (d->format) CFRelease(d->format);
        }
    }} @catch (...) {
        status = -3;
    } @finally {
        free(d);
    }
    return status;
}

static OSStatus configure_decoder(UnionDecoder *d, size_t count, const uint8_t *const *sets,
                                  const size_t *sizes) {
    // Both wire encodings use four-byte big-endian NAL lengths.
    OSStatus status = count == 2
        ? CMVideoFormatDescriptionCreateFromH264ParameterSets(NULL, count, sets, sizes, 4, &d->format)
        : CMVideoFormatDescriptionCreateFromHEVCParameterSets(NULL, count, sets, sizes, 4, NULL, &d->format);
    if (status != noErr) return status;
    if (d->width != 0) {
        // Compare cropped sample pixels, not pixel-aspect-adjusted presentation width.
        CGSize size = CMVideoFormatDescriptionGetPresentationDimensions(d->format, false, true);
        if (size.width != d->width || size.height != d->height) return -2;
        // A decoder can convert to NV12. Reject conflicting source metadata too.
        CFTypeRef depth = CMFormatDescriptionGetExtension(d->format, kCMFormatDescriptionExtension_BitsPerComponent);
        if ((depth && !CFEqual(depth, (__bridge CFNumberRef)@8)) ||
            CMFormatDescriptionGetExtension(d->format, kCMFormatDescriptionExtension_FullRangeVideo) == kCFBooleanTrue)
            return -2;
    }
    NSDictionary *spec = @{ (__bridge NSString *)kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder: @YES };
    NSDictionary *attrs = @{ (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
                             (__bridge NSString *)kCVPixelBufferMetalCompatibilityKey: @YES,
                             (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{} };
    VTDecompressionOutputCallbackRecord cb = { output_callback, d };
    status = VTDecompressionSessionCreate(NULL, d->format, (__bridge CFDictionaryRef)spec,
                                          (__bridge CFDictionaryRef)attrs, &cb, &d->session);
    if (status != noErr) return status;
    CFTypeRef using_hw = NULL;
    @try {
        status = VTSessionCopyProperty(d->session, kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
                                       NULL, &using_hw);
        if (status != noErr) return status;
        return using_hw == kCFBooleanTrue ? noErr : kVTCouldNotFindVideoDecoderErr;
    } @finally {
        if (using_hw) CFRelease(using_hw);
    }
}

void *union_decoder_create(const uint8_t *vps, size_t vps_len,
                           const uint8_t *sps, size_t sps_len,
                           const uint8_t *pps, size_t pps_len,
                           uint32_t width, uint32_t height,
                           UnionOutput output, void *context,
                           int32_t *status_out, int32_t *hardware_out) {
    *status_out = -1; *hardware_out = 0;
    if (!sps || !pps || !output || !context || sps_len < 4 || pps_len < 2 ||
        sps_len > 4096 || pps_len > 4096 || vps_len > 4096 ||
        (vps ? vps_len < 3 || !width || !height : vps_len != 0)) return NULL;
    UnionDecoder *d = calloc(1, sizeof(*d));
    if (!d) return NULL;
    d->output = output; d->context = context; d->width = width; d->height = height;
    const uint8_t *sets[] = { vps, sps, pps };
    const size_t sizes[] = { vps_len, sps_len, pps_len };
    @try { @autoreleasepool {
        *status_out = vps ? configure_decoder(d, 3, sets, sizes)
                          : configure_decoder(d, 2, sets + 1, sizes + 1);
    }} @catch (...) {
        *status_out = -3;
    }
    if (*status_out != noErr) {
        (void)release_decoder(d, NULL);
        return NULL;
    }
    *hardware_out = 1;
    return d;
}
int32_t union_decoder_submit(void *raw, const uint8_t *bytes, size_t length,
                             int64_t pts, int64_t duration, int32_t scale) {
    UnionDecoder *d = raw;
    if (!d || !bytes || length == 0 || length > 4 * 1024 * 1024 ||
        pts < 0 || duration <= 0 || scale <= 0 || pts > INT64_MAX - duration) return -1;
    CMBlockBufferRef block = NULL;
    CMSampleBufferRef sample = NULL;
    @try { @autoreleasepool {
        OSStatus status = CMBlockBufferCreateWithMemoryBlock(NULL, NULL, length, NULL, NULL, 0, length, 0, &block);
        if (status != noErr) return status;
        // Copy: input Vec lifetime is never borrowed by an asynchronous decoder.
        status = CMBlockBufferReplaceDataBytes(bytes, block, 0, length);
        if (status != noErr) return status;
        CMSampleTimingInfo timing = { CMTimeMake(duration, scale), CMTimeMake(pts, scale), kCMTimeInvalid };
        status = CMSampleBufferCreateReady(NULL, block, d->format, 1, 1, &timing, 1, &length, &sample);
        if (status != noErr) return status;
        return VTDecompressionSessionDecodeFrame(d->session, sample, kVTDecodeFrame_EnableAsynchronousDecompression, NULL, NULL);
    }} @catch (...) {
        return -3;
    } @finally {
        if (sample) CFRelease(sample);
        if (block) CFRelease(block);
    }
}
int32_t union_decoder_wait(void *raw) {
    UnionDecoder *d = raw;
    @try {
        return VTDecompressionSessionWaitForAsynchronousFrames(d->session);
    } @catch (...) {
        return -3;
    }
}
int32_t union_decoder_destroy(void *raw, int32_t *invalidated) {
    *invalidated = 0;
    return release_decoder(raw, invalidated);
}
void union_image_retain(void *image) { CVPixelBufferRetain(image); }
void union_image_release(void *image) { CVPixelBufferRelease(image); }

// Used only by the explicit loopback harness to pin the bytes it actually read.
void union_fixture_sha256(const uint8_t *bytes, uint32_t length, uint8_t digest[32]) {
    (void)CC_SHA256(bytes, length, digest);
}

@interface UnionImageRemoval : NSObject {
@public
    atomic_bool completed;
}
@end
@implementation UnionImageRemoval
- (instancetype)init {
    self = [super init];
    if (self) atomic_init(&completed, false);
    return self;
}
@end

#include "keyboard.h"
@class UnionImageInput;
@class UnionDisplay;
typedef struct { int32_t x, y, hit; } ImagePoint;
typedef ImagePoint (*ImageMap)(double, double, uint32_t, uint32_t, double, double);
@class UnionViewerTrial;
// Shared with the Rust window pumps. No exception text or OS object crosses the ABI.
typedef NS_ENUM(int32_t, WindowFailure) {
    WindowPumpFailed = -4,
    ChromeGeometryFailed = -10, ChromeContentFailed = -11, ChromeLayerFailed = -12,
    ChromeException = -13, SharpAttachmentFailed = -14, PictureFitFailed = -15,
};
@interface UnionProbeWindow : NSObject <NSApplicationDelegate> {
@public
    UnionViewerTrial *viewerTrial; // Only installed by the private viewer constructor.
    UnionImageInput *imageInput;
    BOOL ownsButtonPostFilter;
}
@property(strong) NSWindow *window;
@property(strong) AVSampleBufferDisplayLayer *layer;
@property(strong) UnionDisplay *display;
@property BOOL stream;
@property(strong) UnionImageRemoval *removal;
@property(weak) NSApplication *menuApplication;
@property(strong) NSMenu *previousMainMenu;
@property(strong) NSMenu *liveMenu;
@property WindowFailure windowFailure;
@property BOOL fillsUsableHeight;
@property BOOL changingFrame;
@property BOOL closeRequested;
@property BOOL launched;
- (void)toggleChrome:(id)sender;
- (void)closeViewer:(id)sender;
@end

@interface UnionLiveWindow : NSWindow
@end
@implementation UnionLiveWindow
- (BOOL)canBecomeKeyWindow {
    return self.styleMask == NSWindowStyleMaskBorderless || [super canBecomeKeyWindow];
}
- (BOOL)canBecomeMainWindow {
    return self.styleMask == NSWindowStyleMaskBorderless || [super canBecomeMainWindow];
}
@end

static const NSWindowStyleMask titled_style = NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskResizable;
// Only live display owners handle minimizing without ending the event pump.
static const NSWindowStyleMask viewer_titled_style = titled_style | NSWindowStyleMaskMiniaturizable;

static BOOL valid_rect(NSRect rect) {
    return rect.size.width > 0 && rect.size.height > 0 &&
           isfinite(NSMinX(rect)) && isfinite(NSMinY(rect)) &&
           isfinite(NSMaxX(rect)) && isfinite(NSMaxY(rect)) &&
           NSMaxX(rect) > NSMinX(rect) && NSMaxY(rect) > NSMinY(rect);
}

static BOOL rect_inside(NSRect limit, NSRect rect) {
    return valid_rect(limit) && valid_rect(rect) && NSContainsRect(limit, rect);
}

static BOOL frame_for_live_content(Class window_type, NSRect content, NSWindowStyleMask style,
                                   NSRect limit, NSRect *frame) {
    if (!valid_rect(content)) return NO;
    *frame = [window_type frameRectForContentRect:content styleMask:style];
    return rect_inside(limit, *frame) &&
           NSEqualRects(content, [window_type contentRectForFrameRect:*frame styleMask:style]);
}

static BOOL fills_height(NSRect frame, NSRect visible) {
    return NSMinY(frame) == NSMinY(visible) && NSHeight(frame) == NSHeight(visible);
}

static BOOL initial_live_geometry(Class window_type, NSRect visible, NSRect envelope,
                                  BOOL fill, NSRect *content, NSRect *borderless_frame) {
    if (!rect_inside(visible, envelope)) return NO;
    if (fill && fills_height(envelope, visible)) {
        *content = envelope;
        return frame_for_live_content(window_type, *content, NSWindowStyleMaskBorderless,
                                      envelope, borderless_frame);
    }
    // Floating and lab windows preserve the content rectangle across toggles.
    *content = [window_type contentRectForFrameRect:envelope styleMask:titled_style];
    NSRect titled_frame;
    return frame_for_live_content(window_type, *content, titled_style, envelope, &titled_frame) &&
           NSEqualRects(titled_frame, envelope) &&
           frame_for_live_content(window_type, *content, NSWindowStyleMaskBorderless, envelope, borderless_frame);
}

static NSRect live_content_on_screen(NSWindow *window, NSView *view) {
    return [window convertRectToScreen:[view convertRect:view.bounds toView:nil]];
}

static void fail_live_window(UnionProbeWindow *p, WindowFailure cause) {
    if (p.windowFailure) return;
    p.windowFailure = cause;
    @try { [p.window orderOut:nil]; }
    @catch (NSException *exception) { (void)exception; }
    @try { [p.window close]; }
    @catch (NSException *exception) { (void)exception; }
}

#include "display.h"

static void toggle_live_chrome(UnionProbeWindow *p) {
    BOOL mutating = NO;
    @try {
        NSWindow *window = p.window;
        if (!window.visible || p.changingFrame || p.closeRequested ||
            (p.display && (p.display->transitioning || p.display->minimized))) return;
        NSScreen *screen = window.screen;
        NSView *view = window.contentView;
        if (!screen || !view) return;
        NSWindowStyleMask current = window.styleMask;
        if (current & NSWindowStyleMaskFullScreen) return;
        NSWindowStyleMask next = current & NSWindowStyleMaskTitled ? NSWindowStyleMaskBorderless :
            (p.display ? viewer_titled_style : titled_style);
        Class window_type = [window class];
        NSRect frame;
        NSRect visible = screen.visibleFrame;
        NSRect envelope = p.display ? [p.display fittingEnvelope] : window.frame;
        BOOL docked = p.fillsUsableHeight && fills_height(envelope, visible);
        if (docked) {
            // Fit *inside* the original half, including the new title bar.
            // Reusing the trimmed width here would shrink every round trip.
            frame = p.display ? [p.display fittedFrameIn:envelope style:next] : envelope;
            if (!rect_inside(visible, frame)) return;
        } else {
            // Keep the original, untrimmed floating placement in the new
            // style too. Pixel Perfect must be able to reclaim that space.
            NSRect original = [window_type contentRectForFrameRect:envelope styleMask:current];
            if (!frame_for_live_content(window_type, original, next, visible, &envelope) ||
                !frame_for_live_content(window_type, live_content_on_screen(window, view),
                                        next, visible, &frame)) return;
        }
        if ((next & NSWindowStyleMaskTitled) && frame.size.width < [window_type minFrameWidthWithTitle:window.title styleMask:next]) return;
        NSSize min_size = window.minSize;
        if (frame.size.width < min_size.width || frame.size.height < min_size.height) return;

        BOOL restoreKeyboard = p->imageInput && window.keyWindow && window.firstResponder == view;
        mutating = YES;
        p.changingFrame = YES;
        [p.display invalidateMapping];
        window.styleMask = next;
        // The style setter may rebuild the hierarchy. Restore the tracking
        // and keyboard client *before* sizing, not after sizing its replacement.
        if (p->imageInput && window.contentView != view) window.contentView = view;
        [window setFrame:frame display:NO];
        NSView *installed = window.contentView;
        if (!installed || (p->imageInput && (installed != view || window.delegate != p.display))) {
            fail_live_window(p, ChromeContentFailed);
            return;
        }
        [installed layoutSubtreeIfNeeded];
        if (restoreKeyboard && window.keyWindow && window.firstResponder != installed &&
            (![window makeFirstResponder:installed] || window.firstResponder != installed)) {
            fail_live_window(p, ChromeContentFailed);
            return;
        }
        // AppKit constrains the requested frame and rounds backing pixels.
        // The installed bounds drive both rendering and pointer mapping.
        if (((window.styleMask ^ next) & NSWindowStyleMaskTitled) ||
            !valid_rect(window.frame) || !valid_rect(installed.bounds) ||
            !NSIntersectsRect(visible, live_content_on_screen(window, installed))) {
            fail_live_window(p, ChromeGeometryFailed);
            return;
        }
        if (!installed.wantsLayer) installed.wantsLayer = YES;
        CALayer *backing = installed.layer;
        BOOL sharp = p.display && p.display->layout.mode == DisplaySharp;
        AVSampleBufferDisplayLayer *video = p.layer;
        if (!backing || !video) { fail_live_window(p, ChromeLayerFailed); return; }
        if (!sharp && video.superlayer != backing) {
            [video removeFromSuperlayer];
            [backing addSublayer:video];
        }
        [p.display recordEnvelope:envelope];
        p.changingFrame = NO;
        [p.display windowGeometryChanged];
        // Sharp attaches and verifies its own swap chain during refresh.
        // The unused AV layer is not evidence about the visible picture.
        if (!sharp) {
            if (!p.display) video.frame = installed.bounds;
            NSRect expected = p.display ? p.display->layout.frame : installed.bounds;
            if (video.superlayer != backing || !NSEqualRects(video.frame, expected))
                fail_live_window(p, ChromeLayerFailed);
        }
    } @catch (NSException *exception) {
        (void)exception;
        if (mutating) fail_live_window(p, ChromeException);
    } @finally {
        if (mutating) p.changingFrame = NO;
    }
}

@implementation UnionProbeWindow
- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    // This child pumps AppKit from Rust, not NSApplication.run. Let that
    // owner disconnect QUIC, drain the decoder and write the final receipt.
    // AppKit's default terminate: exits immediately; a modal wait would
    // prevent the same thread from servicing the disconnect.
    if (sender == self.menuApplication && self.liveMenu) self.closeRequested = YES;
    return NSTerminateCancel;
}
- (void)toggleChrome:(id)sender {
    (void)sender;
    if (self.liveMenu && !self.windowFailure) toggle_live_chrome(self);
}
- (void)closeViewer:(id)sender {
    (void)sender;
    if (!self.liveMenu || self.windowFailure) return;
    if (self.display) {
        self.closeRequested = YES;
        return;
    }
    @try { if (self.window.visible) [self.window close]; }
    @catch (NSException *exception) { (void)exception; fail_live_window(self, WindowPumpFailed); }
}
@end

static void publish_live_menu(UnionProbeWindow *p, NSApplication *app, NSMenu *menu) {
    p.previousMainMenu = app.mainMenu;
    p.menuApplication = app;
    p.liveMenu = menu; // Track ownership even if the setter throws after publication.
    if (p.display) app.delegate = p;
    app.mainMenu = menu;
}

static BOOL install_live_menu(UnionProbeWindow *p, NSApplication *app) {
    NSMenu *main = [[NSMenu alloc] initWithTitle:@"Union"];
    NSMenu *commands = [[NSMenu alloc] initWithTitle:@"Union"];
    NSMenuItem *root = [[NSMenuItem alloc] initWithTitle:@"Union" action:NULL keyEquivalent:@""];
    NSMenuItem *toggle = [[NSMenuItem alloc] initWithTitle:@"Toggle Window Chrome"
        action:@selector(toggleChrome:) keyEquivalent:@""];
    NSMenuItem *close = [[NSMenuItem alloc] initWithTitle:@"Close Viewer"
        action:@selector(closeViewer:) keyEquivalent:@"w"];
    if (!app || !main || !commands || !root || !toggle || !close || (p.display && app.delegate)) return NO;
    // NSMenuItem targets are weak. Closing must not rely on a title-bar button.
    toggle.target = p;
    close.target = p;
    close.keyEquivalentModifierMask = NSEventModifierFlagCommand;
    [commands addItem:toggle];
    [commands addItem:close];
    root.submenu = commands;
    [main addItem:root];
    [p.display installInMenu:main];
    if (p.display) {
        [commands addItem:NSMenuItem.separatorItem];
        NSMenuItem *quit = [commands addItemWithTitle:@"Quit Union Viewer" action:@selector(terminate:) keyEquivalent:@"q"];
        quit.target = app;
        NSMenu *windowMenu = [[NSMenu alloc] initWithTitle:@"Window"];
        NSMenuItem *minimize = [windowMenu addItemWithTitle:@"Minimize" action:@selector(performMiniaturize:) keyEquivalent:@"m"];
        minimize.target = p.window;
        [main addItemWithTitle:@"Window" action:NULL keyEquivalent:@""].submenu = windowMenu;
    }
    publish_live_menu(p, app, main);
    return YES;
}

static void clear_live_menu(UnionProbeWindow *p) {
    NSMenu *menu = p.liveMenu;
    if (!menu) return;
    p.liveMenu = nil; // Reject stale actions before any AppKit calls in teardown.
    NSMenu *previous = p.previousMainMenu;
    p.previousMainMenu = nil;
    NSApplication *app = p.menuApplication;
    p.menuApplication = nil;
    if (app.delegate == p) app.delegate = nil;
    if (app.mainMenu == menu) app.mainMenu = previous;
}

// Also the POD readiness discriminants interpreted by Rust.
typedef enum { ViewerTapNone, ViewerTapPhysical, ViewerTapButton } UnionViewerTapSource;
static BOOL attach_viewer_trial(UnionProbeWindow *p, NSApplication *app, UnionViewerTapSource source);
static BOOL install_viewer_trial_button(UnionViewerTrial *trial, CGFloat scale);
static BOOL install_viewer_trial_status(UnionViewerTrial *trial, NSRect bounds, CGFloat scale);
static int32_t detach_viewer_trial(UnionProbeWindow *p);
static BOOL attach_image_input(UnionProbeWindow *p, ImageMap map);
static int32_t detach_image_input(UnionProbeWindow *p);

// Every owned-window teardown action is independent: a renderer exception must
// not prevent detachment or closing. Keep the first failure sticky.
static int32_t cleanup_window(UnionProbeWindow *p) {
    int32_t result = p && p->viewerTrial ? detach_viewer_trial(p) : 0;
    if (p && p->imageInput) result = detach_image_input(p);
    else if (p.display) {
        @try { p.window.delegate = nil; }
        @catch (NSException *exception) { (void)exception; result = -2; }
    }
    @try {
        if (p.display && p.display->sharp) {
            [p.display->sharp detach];
            if (![p.display->sharp discardUntil:dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)]) result = -3;
        }
    } @catch (NSException *exception) { (void)exception; result = -2; }
    @try { [p.display saveWindow]; }
    @catch (NSException *exception) { (void)exception; result = -2; }
    p.display = nil;
    @try { clear_live_menu(p); }
    @catch (NSException *exception) { (void)exception; result = -2; }
    // Streaming teardown disposes of the layer and its renderer instead of
    // waiting or issuing another flush while async removal may be pending.
    @try { if (!p.stream) [p.layer.sampleBufferRenderer flush]; }
    @catch (NSException *exception) { (void)exception; result = -2; }
    @try { [p.layer removeFromSuperlayer]; }
    @catch (NSException *exception) { (void)exception; result = -2; }
    @try { [p.window orderOut:nil]; }
    @catch (NSException *exception) { (void)exception; result = -2; }
    @try { [p.window close]; }
    @catch (NSException *exception) { (void)exception; result = -2; }
    return result;
}

// Matches Rust's repr(C) Rect. The callback has no context, is called only
// synchronously on the main thread, and is never retained.
typedef struct { double x, y, w, h; } UnionWindowFrame;
typedef UnionWindowFrame (*UnionWindowPlacement)(UnionWindowFrame visible);

// The singleton may outlive the lab window. Its override filters only while
// the exact lab window is being constructed or owned; other posts still use
// AppKit. The bit is atomic because postEvent: need not read any window on
// the posting thread. This is not hardware attestation.
static atomic_bool viewerButtonPostFilter;
// Main-thread only; borrows the exact retain transferred by button setup.
// Compare the opaque value before interpreting it as an Objective-C object.
static void *liveButtonTraceOwner;

static BOOL viewer_button_allows_local_post(NSEventType type) {
    return (type != NSEventTypeLeftMouseDown && type != NSEventTypeLeftMouseUp) ||
        !atomic_load(&viewerButtonPostFilter);
}

@interface UnionViewerButtonApplication : NSApplication
@end
@implementation UnionViewerButtonApplication
- (void)postEvent:(NSEvent *)event atStart:(BOOL)atStart {
    if (viewer_button_allows_local_post(event.type)) [super postEvent:event atStart:atStart];
}
@end

static DisplayMode initial_display_mode(BOOL interactive, BOOL launched, NSNumber *saved) {
    if ([saved isEqual:@(DisplayFit)]) return DisplayFit;
    if ([saved isEqual:@(DisplayPixel)]) return DisplayPixel;
    if ([saved isEqual:@(DisplaySharp)]) return DisplaySharp;
    return interactive && launched ? DisplaySharp : DisplayFit;
}

static void *create_window(BOOL stream, NSString *title, UnionWindowPlacement placement, BOOL shiftTrial,
                           UnionViewerTapSource source, ImageMap map, BOOL desktopEligible) {
    if (![NSThread isMainThread]) return NULL;
    UnionProbeWindow *p = nil;
    @try { @autoreleasepool {
        if (source == ViewerTapButton) {
            // Refuse to attach to an earlier application with a different
            // posting policy. No swizzling or global event monitoring.
            if (NSApp || ![[UnionViewerButtonApplication sharedApplication]
                    isMemberOfClass:UnionViewerButtonApplication.class]) return NULL;
        } else {
            [NSApplication sharedApplication];
        }
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        [NSApp finishLaunching];
        NSScreen *screen = [NSScreen mainScreen];
        if (!screen) return NULL;
        NSRect visible = [screen visibleFrame];
        NSWindowStyleMask style = titled_style;
        Class window_type = [NSWindow class];
        NSRect frame = NSZeroRect;
        NSRect envelope = NSZeroRect;
        NSRect content;
        const char *desktop = desktopEligible ? getenv("UNION_DESKTOP") : NULL;
        BOOL launched = desktop && !strcmp(desktop, "1");
        const char *ephemeral = launched ? getenv("UNION_EPHEMERAL_DISPLAY") : NULL;
        BOOL remember = launched && !ephemeral;
        NSDictionary *saved = remember && placement ?
            [NSUserDefaults.standardUserDefaults dictionaryForKey:display_defaults] : nil;
        DisplayMode mode = initial_display_mode(map != NULL, launched, saved[@"mode"]);
        BOOL right = NO;
        if (placement) {
            UnionWindowFrame usable = {visible.origin.x, visible.origin.y, visible.size.width, visible.size.height};
            UnionWindowFrame target = placement(usable);
            envelope = NSMakeRect(target.x, target.y, target.w, target.h);
            right = NSMidX(envelope) > NSMidX(visible);
            window_type = [UnionLiveWindow class];
            style = NSWindowStyleMaskBorderless;
            if (!initial_live_geometry(window_type, visible, envelope, desktopEligible, &content, &frame)) return NULL;
            if (remember) {
                if (saved) restore_display_frame(saved, right, NSScreen.screens, window_type, title, &envelope, &content, &frame);
                if ([saved[@"chrome"] isEqual:@YES]) {
                    style = viewer_titled_style;
                    frame = envelope;
                    content = [window_type contentRectForFrameRect:frame styleMask:style];
                }
            }
        } else {
            content = NSMakeRect(NSMinX(visible), NSMinY(visible) + visible.size.height * 0.2,
                                 visible.size.width * 0.5, visible.size.height * 0.6);
        }
        p = [UnionProbeWindow new];
        p.stream = stream;
        p.launched = launched;
        p.fillsUsableHeight = desktopEligible;
        p.window = [[window_type alloc] initWithContentRect:content styleMask:style
            backing:NSBackingStoreBuffered defer:NO];
        [p.window setReleasedWhenClosed:NO];
        p.window.title = title;
        // Explicit global outer frame in logical points, before ordering the
        // window. No initializer/screen origin offset or backing-scale conversion.
        if (placement) [p.window setFrame:frame display:NO];
        if (map) p.window.contentView = [[UnionKeyboardView alloc] initWithFrame:p.window.contentView.bounds];
        NSView *view = p.window.contentView;
        view.wantsLayer = YES;
        p.layer = [AVSampleBufferDisplayLayer new];
        p.layer.frame = view.bounds;
        p.layer.autoresizingMask = kCALayerWidthSizable | kCALayerHeightSizable;
        p.layer.videoGravity = AVLayerVideoGravityResizeAspect;
        [view.layer addSublayer:p.layer];
        if (placement) {
            NSRect framed;
            // Read back the placed view: AppKit may have constrained the initial frame.
            if (!rect_inside(envelope, p.window.frame) || !view || !view.layer || !p.layer ||
                p.layer.superlayer != view.layer ||
                !frame_for_live_content(window_type, live_content_on_screen(p.window, view), style, envelope, &framed) ||
                !NSEqualRects(framed, frame) ||
                framed.size.width < [window_type minFrameWidthWithTitle:title styleMask:shiftTrial ? titled_style : viewer_titled_style]) {
                cleanup_window(p);
                return NULL;
            }
            if (!shiftTrial) {
                if (map) {
                    if (!attach_image_input(p, map)) { cleanup_window(p); return NULL; }
                } else p.display = [UnionDisplay new];
                if (![p.display attach:p mode:mode]) { cleanup_window(p); return NULL; }
                if (desktopEligible && (desktop || mode == DisplaySharp)) {
                    p.display->sharp = [UnionSharpQueue new];
                    [p.display->sharp prepare];
                }
            }
            if (!install_live_menu(p, NSApp)) { cleanup_window(p); return NULL; }
        }
        if (shiftTrial) {
            p.layer.hidden = YES; // Fixed local cue, never a captured or decoded image.
            if (!attach_viewer_trial(p, NSApp, source)) { cleanup_window(p); return NULL; }
            if ((source != ViewerTapNone &&
                    !install_viewer_trial_status(p->viewerTrial, view.bounds, p.window.backingScaleFactor)) ||
                    (source == ViewerTapButton && !install_viewer_trial_button(p->viewerTrial, p.window.backingScaleFactor))) {
                cleanup_window(p);
                return NULL;
            }
            [p.window orderFront:nil]; // Normal user-driven activation/key focus only.
        } else if (map) {
            [p.window orderFrontRegardless]; // No activation until a fresh image crossing.
        } else {
            [p.window makeKeyAndOrderFront:nil];
            [p.window orderFrontRegardless];
        }
        [CATransaction flush];
        if (remember) [p.display rememberWindow:right];
        return (void *)CFBridgingRetain(p);
    }} @catch (NSException *exception) {
        (void)exception;
        cleanup_window(p); // Also close a partially constructed/ordered window.
        return NULL;
    }
}
void *union_window_create(void) {
    return create_window(NO, @"Union — LOCAL_MAC_SYNTHETIC native decode probe", NULL, NO, ViewerTapNone, NULL, NO);
}
void *union_window_stream_create(void) {
    return create_window(YES, @"Union — LOCAL_MAC_SYNTHETIC typed loopback probe", NULL, NO, ViewerTapNone, NULL, NO);
}
void *union_window_view_create(UnionWindowPlacement placement) {
    if (!placement) return NULL;
    return create_window(YES, @"Union — View only", placement, NO, ViewerTapNone, NULL, YES);
}
void *union_input_window_create(UnionWindowPlacement placement, ImageMap map, int32_t paired) {
    if (!placement || !map) return NULL;
    NSString *title = paired ? @"Union — Remote control (Ctrl Option Esc to pause)" : @"Union — Local input lab";
    return create_window(YES, title, placement, NO, ViewerTapNone, map, paired != 0);
}

typedef void *(*UnionViewerButtonFactory)(UnionWindowPlacement placement);
static void *viewer_button_window_setup(UnionWindowPlacement placement, UnionViewerButtonFactory create) {
    if (![NSThread isMainThread] || NSApp) return NULL;
    // Begin before singleton creation, so no local edge can be queued during
    // AppKit startup and later stand in for an operator's click.
    bool inactive = false;
    if (!atomic_compare_exchange_strong(&viewerButtonPostFilter, &inactive, true)) return NULL;
    BOOL transferred = NO;
    @try {
        void *raw = create(placement);
        if (raw) {
            __unsafe_unretained UnionProbeWindow *owner = (__bridge UnionProbeWindow *)raw;
            owner->ownsButtonPostFilter = YES;
            liveButtonTraceOwner = raw;
            transferred = YES;
        }
        return raw;
    } @catch (NSException *exception) { (void)exception; return NULL; }
    @finally { if (!transferred) atomic_store(&viewerButtonPostFilter, false); }
}

static void *create_button_window(UnionWindowPlacement placement) {
    return create_window(YES, @"Union — Lab Shift tap", placement, YES, ViewerTapButton, NULL, NO);
}

void *union_window_trial_create(UnionWindowPlacement placement, int32_t source) {
    if (!placement || (source != ViewerTapNone && source != ViewerTapPhysical && source != ViewerTapButton)) return NULL;
    if (source == ViewerTapButton) return viewer_button_window_setup(placement, create_button_window);
    return create_window(YES, @"Union — Left Shift trial", placement, YES, (UnionViewerTapSource)source, NULL, NO);
}

// Separate solid-content probe. Native callbacks only latch facts on this
// window's owner or the mailbox; no renderer, input forwarding, or Rust owner reentry.
#include <dispatch/dispatch.h>
#include <os/lock.h>

typedef NS_ENUM(unsigned, UnionFocusStage) {
    FocusIdle, FocusClickDown, FocusGesture, FocusRequested, FocusConfirmed,
};

@class UnionFocusProbe;
@interface UnionFocusContent : NSView
@property(weak) UnionFocusProbe *probe;
@property(strong) NSTrackingArea *tracking;
@end

// Workspace notifications with queue:nil run on the posting thread. The block
// retains this mailbox and an immutable comparison identity, not the UI owner.
@interface UnionFocusTransitions : NSObject {
@public
    os_unfair_lock gate;
    dispatch_group_t callbacks;
    uint64_t epoch, foreign;
    unsigned inFlight;
    BOOL stopped;
}
@end
@implementation UnionFocusTransitions
- (instancetype)init {
    self = [super init];
    if (self) {
        gate = OS_UNFAIR_LOCK_INIT;
        callbacks = dispatch_group_create();
        if (!callbacks) return nil;
    }
    return self;
}
@end

typedef struct { uint64_t epoch, foreign; } UnionFocusStamp;

static BOOL focus_observer_enter(UnionFocusTransitions *t) {
    os_unfair_lock_lock(&t->gate);
    // Saturation is a permanent ambiguity, never a wrap or an ABA.
    if (!t->stopped && t->inFlight == 64) t->epoch = UINT64_MAX;
    BOOL admitted = !t->stopped && t->epoch != UINT64_MAX;
    if (admitted) {
        ++t->epoch;
        ++t->inFlight;
        dispatch_group_enter(t->callbacks);
    }
    os_unfair_lock_unlock(&t->gate);
    return admitted;
}

static void focus_observer_finish(UnionFocusTransitions *t, BOOL foreign) {
    os_unfair_lock_lock(&t->gate);
    if (foreign) ++t->foreign;
    --t->inFlight;
    os_unfair_lock_unlock(&t->gate);
    // All callback work is complete; no mailbox publication after leaving.
    dispatch_group_leave(t->callbacks);
}

static void focus_observer_stop(UnionFocusTransitions *t) {
    if (!t) return;
    os_unfair_lock_lock(&t->gate);
    t->stopped = YES;
    os_unfair_lock_unlock(&t->gate);
}

static BOOL focus_observer_drained(UnionFocusTransitions *t) {
    // Called only by the main owner after closing admission and deregistering.
    // No locks or run-loop service here. A timeout is a cleanup failure;
    // outstanding blocks still own their independent mailbox.
    return !t || dispatch_group_wait(t->callbacks,
        dispatch_time(DISPATCH_TIME_NOW, 50 * NSEC_PER_MSEC)) == 0;
}

static BOOL focus_transition_stamp(UnionFocusTransitions * __unsafe_unretained t, UnionFocusStamp *stamp) {
    // The caller keeps the mailbox live for this synchronous read. Do not
    // retain it here: releasing on return would follow the final unlock.
    if (!t || !os_unfair_lock_trylock(&t->gate)) return NO;
    BOOL clear = !t->stopped && t->inFlight == 0 && t->epoch != UINT64_MAX;
    if (clear) *stamp = (UnionFocusStamp){ t->epoch, t->foreign };
    os_unfair_lock_unlock(&t->gate);
    return clear;
}

@interface UnionFocusProbe : UnionProbeWindow <NSWindowDelegate>
@property(strong) UnionFocusContent *content;
@property(strong) NSApplication *app;
@property(strong) NSWorkspace *workspace;
@property(strong) NSRunningApplication *current;
@property(strong) NSRunningApplication *prior;
@property(strong) UnionFocusTransitions *transitions;
@property(strong) id workspaceObserver;
@property uint64_t atGesture;
@property UnionFocusStage stage;
@property BOOL hover;
@property BOOL hoverArmed;
@property BOOL disarmed;
@property BOOL exited;
@property BOOL lost;
@property BOOL drag;
@property BOOL closed;
@property BOOL pauseEscapeDown; // B5-only pairing on the main-thread owner.
- (BOOL)pointerInside;
- (NSUInteger)pressedMouseButtons;
- (BOOL)motionTransitionStamp:(UnionFocusStamp *)stamp;
@end

static BOOL focus_inside(UnionFocusProbe *p, NSPoint point) {
    NSView *view = p.content;
    return view.window == p.window && [view mouse:[view convertPoint:point fromView:nil] inRect:view.visibleRect];
}

static BOOL focus_owns(UnionFocusProbe *p) {
    return !p.closed && p.window.visible && (p.window.occlusionState & NSWindowOcclusionStateVisible) &&
        p.app.active && p.app.keyWindow == p.window && p.window.keyWindow &&
        [p.workspace.frontmostApplication isEqual:p.current];
}

static BOOL eligible_prior(NSRunningApplication *target, NSRunningApplication *current) {
    return target && ![target isEqual:current] && !target.terminated && !target.hidden &&
        target.activationPolicy == NSApplicationActivationPolicyRegular;
}

static void focus_begin(UnionFocusProbe *p, UnionFocusStage stage) {
    UnionFocusStamp stamp;
    if (!focus_transition_stamp(p.transitions, &stamp)) { p.lost = YES; return; }
    p.atGesture = stamp.foreign;
    p.stage = stage;
    if (!p.app.active) {
        NSRunningApplication *front = p.workspace.frontmostApplication;
        if (eligible_prior(front, p.current) && front.active) p.prior = front;
        // A missing/ambiguous prior never becomes eligible later.
    }
}

@implementation UnionFocusContent
- (BOOL)acceptsFirstMouse:(NSEvent *)event {
    return event.window == self.window;
}
- (void)mouseDown:(NSEvent *)event {
    UnionFocusProbe *p = self.probe;
    if (p && !p.disarmed && !p.hover && p.stage == FocusIdle && !p.lost && event.window == p.window &&
        focus_inside(p, event.locationInWindow)) focus_begin(p, FocusClickDown);
}
- (void)mouseUp:(NSEvent *)event {
    UnionFocusProbe *p = self.probe;
    if (!p || p.stage != FocusClickDown) return;
    if (event.window != p.window || !focus_inside(p, event.locationInWindow)) p.lost = YES;
    else p.stage = FocusGesture;
}
- (void)mouseEntered:(NSEvent *)event {
    UnionFocusProbe *p = self.probe;
    if (!p) return;
    if (event.window != p.window || event.trackingArea != self.tracking) {
        if (p.stage != FocusIdle) p.lost = YES;
        return;
    }
    if (p.exited) p.lost = YES; // A reentry supersedes the pending return.
    if (!p.disarmed && p.hover && p.hoverArmed && p.stage == FocusIdle && !p.lost &&
        !p.pressedMouseButtons && focus_inside(p, event.locationInWindow))
        focus_begin(p, FocusGesture);
}
- (void)mouseExited:(NSEvent *)event {
    UnionFocusProbe *p = self.probe;
    if (!p || p.stage == FocusIdle) return;
    if (event.window != p.window || event.trackingArea != self.tracking || p.stage != FocusConfirmed)
        p.lost = YES;
    else p.exited = YES;
}
@end

static void focus_interrupt(UnionFocusProbe *p) {
    if (p.stage != FocusIdle) p.lost = YES;
}

@implementation UnionFocusProbe
- (BOOL)pointerInside {
    return focus_inside(self, [self.window convertPointFromScreen:NSEvent.mouseLocation]);
}
- (NSUInteger)pressedMouseButtons { return NSEvent.pressedMouseButtons; }
- (BOOL)motionTransitionStamp:(UnionFocusStamp *)stamp {
    // The FFI caller retains this owner, which keeps its mailbox alive. Do
    // not use a property getter that can leave an autoreleased reference.
    return focus_transition_stamp(_transitions, stamp);
}
- (void)appWillResign:(NSNotification *)note {
    (void)note;
    self.pauseEscapeDown = NO;
    focus_interrupt(self);
}
- (void)windowDidResignKey:(NSNotification *)note {
    (void)note;
    self.pauseEscapeDown = NO;
    focus_interrupt(self);
}
- (void)windowWillClose:(NSNotification *)note {
    (void)note;
    self.closed = YES;
    self.pauseEscapeDown = NO;
    self.prior = nil;
}
- (void)windowDidChangeOcclusionState:(NSNotification *)note {
    (void)note;
    if (self.stage == FocusConfirmed && !(self.window.occlusionState & NSWindowOcclusionStateVisible))
        self.lost = YES;
}
- (void)windowDidMove:(NSNotification *)note { (void)note; focus_interrupt(self); }
- (void)windowDidResize:(NSNotification *)note { (void)note; focus_interrupt(self); }
- (void)windowDidChangeScreen:(NSNotification *)note { (void)note; focus_interrupt(self); }
@end

static BOOL install_focus_menu(UnionFocusProbe *p) {
    NSMenu *main = [[NSMenu alloc] initWithTitle:@"Union"];
    NSMenu *commands = [[NSMenu alloc] initWithTitle:@"Union"];
    NSMenuItem *root = [[NSMenuItem alloc] initWithTitle:@"Union" action:NULL keyEquivalent:@""];
    NSMenuItem *close = [[NSMenuItem alloc] initWithTitle:@"Close Viewer"
        action:@selector(closeViewer:) keyEquivalent:@"w"];
    if (!main || !commands || !root || !close) return NO;
    close.target = p;
    close.keyEquivalentModifierMask = NSEventModifierFlagCommand;
    [commands addItem:close];
    root.submenu = commands;
    [main addItem:root];
    publish_live_menu(p, NSApp, main);
    return YES;
}

static int32_t cleanup_focus(UnionFocusProbe *p) {
    UnionFocusTransitions *transitions = p.transitions;
    focus_observer_stop(transitions);
    p.closed = YES;
    p.prior = nil;
    int32_t result = 0;
    @try { [NSNotificationCenter.defaultCenter removeObserver:p]; }
    @catch (NSException *exception) { (void)exception; result = -2; }
    @try {
        if (p.workspaceObserver) [p.workspace.notificationCenter removeObserver:p.workspaceObserver];
        p.workspaceObserver = nil;
    } @catch (NSException *exception) { (void)exception; result = -2; }
    if (!focus_observer_drained(transitions)) result = -3;
    p.content.probe = nil;
    @try { p.window.delegate = nil; }
    @catch (NSException *exception) { (void)exception; result = -2; }
    int32_t window = cleanup_window(p);
    return result != 0 ? result : window;
}

static void focus_status(UnionFocusProbe *p, int32_t state) {
    switch (state) {
        case 0:
            p.window.title = p.hover ? @"Union Focus Probe — Waiting: hover into panel" : @"Union Focus Probe — Waiting: click panel";
            p.content.layer.backgroundColor = NSColor.darkGrayColor.CGColor;
            break;
        case 1:
            p.window.title = @"Union Focus Probe — Confirming local app/window focus";
            p.content.layer.backgroundColor = NSColor.systemOrangeColor.CGColor;
            break;
        case 2:
            p.window.title = @"Union Focus Probe — Waiting for lease acknowledgement";
            p.content.layer.backgroundColor = NSColor.systemOrangeColor.CGColor;
            break;
        case 4:
            p.window.title = @"Union Focus Probe — Releasing lease";
            p.content.layer.backgroundColor = NSColor.systemOrangeColor.CGColor;
            break;
        case 5:
            p.window.title = @"Union Focus Probe — Host lease cleared";
            p.content.layer.backgroundColor = NSColor.systemBlueColor.CGColor;
            break;
        case 6:
            p.window.title = @"Union Focus Probe — Stopped without verified handoff";
            p.content.layer.backgroundColor = NSColor.darkGrayColor.CGColor;
            break;
    }
}

static void (^focus_workspace_callback(UnionFocusTransitions *transitions, NSRunningApplication *current))(NSNotification *) {
    return ^(NSNotification *note) {
        if (!focus_observer_enter(transitions)) return;
        BOOL foreign = YES; // Unclassified/exceptional notification vetoes.
        @try {
            foreign = ![current isEqual:note.userInfo[NSWorkspaceApplicationKey]];
        } @catch (NSException *exception) {
            (void)exception;
        } @finally {
            focus_observer_finish(transitions, foreign);
        }
    };
}

void *union_focus_window_create(UnionWindowPlacement placement, int32_t hover) {
    if (![NSThread isMainThread] || !placement) return NULL;
    UnionFocusProbe *p = nil;
    @try { @autoreleasepool {
        [NSApplication sharedApplication];
        if (![NSApp setActivationPolicy:NSApplicationActivationPolicyRegular]) return NULL;
        [NSApp finishLaunching];
        NSScreen *screen = NSScreen.mainScreen;
        if (!screen) return NULL;
        NSRect visible = screen.visibleFrame;
        UnionWindowFrame target = placement((UnionWindowFrame){NSMinX(visible), NSMinY(visible), NSWidth(visible), NSHeight(visible)});
        NSRect frame = NSMakeRect(target.x, target.y, target.w, target.h);
        if (!rect_inside(visible, frame)) return NULL;
        NSWindowStyleMask style = NSWindowStyleMaskTitled | NSWindowStyleMaskClosable;
        NSRect content = [NSWindow contentRectForFrameRect:frame styleMask:style];
        NSRect checked;
        if (!frame_for_live_content(NSWindow.class, content, style, frame, &checked) ||
            !NSEqualRects(checked, frame)) return NULL;
        p = [UnionFocusProbe new];
        p.app = NSApp;
        p.workspace = NSWorkspace.sharedWorkspace;
        p.stream = YES; // Shared window cleanup must not run a renderer drain.
        p.hover = hover != 0;
        p.current = NSRunningApplication.currentApplication;
        p.window = [[NSWindow alloc] initWithContentRect:content styleMask:style backing:NSBackingStoreBuffered defer:NO];
        p.window.releasedWhenClosed = NO;
        p.window.movable = NO;
        [p.window setFrame:frame display:NO];
        p.content = [[UnionFocusContent alloc] initWithFrame:p.window.contentView.bounds];
        p.content.probe = p;
        p.content.wantsLayer = YES;
        p.window.contentView = p.content;
        p.window.delegate = p;
        NSTrackingAreaOptions options = NSTrackingMouseEnteredAndExited | NSTrackingInVisibleRect |
            NSTrackingEnabledDuringMouseDrag | (p.hover ? NSTrackingActiveAlways : NSTrackingActiveInActiveApp);
        p.content.tracking = [[NSTrackingArea alloc] initWithRect:NSZeroRect options:options owner:p.content userInfo:nil];
        if (!p.current || !p.content.layer || !p.content.tracking || !NSEqualRects(frame, p.window.frame) ||
            !install_focus_menu(p)) { cleanup_focus(p); return NULL; }
        [p.content addTrackingArea:p.content.tracking];
        [NSNotificationCenter.defaultCenter addObserver:p selector:@selector(appWillResign:)
            name:NSApplicationWillResignActiveNotification object:NSApp];
        UnionFocusTransitions *transitions = [UnionFocusTransitions new];
        if (!transitions) { cleanup_focus(p); return NULL; }
        p.transitions = transitions;
        p.workspaceObserver = [p.workspace.notificationCenter
            addObserverForName:NSWorkspaceDidActivateApplicationNotification object:nil queue:nil
            usingBlock:focus_workspace_callback(transitions, p.current)];
        if (!p.workspaceObserver) { cleanup_focus(p); return NULL; }
        focus_status(p, 0);
        // No activation or key-window request on launch.
        [p.window orderFrontRegardless];
        return (void *)CFBridgingRetain(p);
    }} @catch (NSException *exception) {
        (void)exception;
        if (p) cleanup_focus(p);
        return NULL;
    }
}

// AppKit's device-independent keyCode; kVK_Escape in the installed macOS
// SDK's Carbon/HIToolbox Events.h. No Carbon header or link dependency.
static const unsigned short focus_escape_key_code = 0x35;

static BOOL focus_consume_local_escape(UnionFocusProbe *p, NSEvent *event, BOOL *ownerLost) {
    NSEventType type = event.type;
    if (type != NSEventTypeKeyDown && type != NSEventTypeKeyUp) return NO;
    NSWindow *window = p.window;
    if (p.closed || !window || event.window != window) return NO;
    if (!p.app.active || p.app.keyWindow != window || !window.keyWindow) {
        p.pauseEscapeDown = NO;
        if (ownerLost) *ownerLost = YES;
        return NO;
    }
    if (event.keyCode != focus_escape_key_code) return NO;

    if (type == NSEventTypeKeyUp) {
        BOOL paired = p.pauseEscapeDown;
        p.pauseEscapeDown = NO;
        return paired;
    }
    // A repeat may belong to a down we never saw. Only a fresh owned down
    // can start the pause. Repeats and up of an accepted down ignore modifiers.
    if (event.isARepeat) return p.pauseEscapeDown;
    const NSEventModifierFlags required = NSEventModifierFlagControl | NSEventModifierFlagOption;
    p.pauseEscapeDown = (event.modifierFlags & required) == required;
    if (!p.pauseEscapeDown) return NO;

    // Independent of pointer position, focus stage and lease ACK. The
    // serialized scheduler sees loss before any subsequent ordinary work.
    p.lost = YES;
    p.disarmed = YES;
    p.prior = nil;
    return YES;
}

static void focus_event(UnionFocusProbe *p, NSEvent *event) {
    if (p.stage == FocusIdle || p.disarmed) return;
    switch (event.type) {
        case NSEventTypeLeftMouseDragged: case NSEventTypeRightMouseDragged: case NSEventTypeOtherMouseDragged:
        case NSEventTypeLeftMouseDown: case NSEventTypeRightMouseDown: case NSEventTypeOtherMouseDown:
            // First click-down enters the stage inside sendEvent below. Any
            // subsequent down or drag introduces conflicting native intent.
            p.drag = YES;
            break;
        case NSEventTypeLeftMouseUp:
            if (p.stage == FocusClickDown && event.window != p.window) p.lost = YES;
            break;
        case NSEventTypeKeyDown: case NSEventTypeScrollWheel:
            p.lost = YES; // conflicting intent; still dispatch the native event
            break;
        default: break;
    }
}

static void focus_check(UnionFocusProbe *p) {
    if (p.stage == FocusIdle) return;
    const NSUInteger buttons = p.pressedMouseButtons;
    if (p.stage == FocusClickDown && buttons == 0) p.lost = YES; // unmatched up
    if (p.stage == FocusClickDown ? (buttons & ~1UL) != 0 : buttons != 0) p.drag = YES;
    UnionFocusStamp stamp;
    if (!focus_transition_stamp(p.transitions, &stamp) || stamp.foreign != p.atGesture ||
        (p.stage == FocusConfirmed && !focus_owns(p))) p.lost = YES;
    if (p.stage != FocusConfirmed && !p.app.active &&
        (!p.prior || ![p.workspace.frontmostApplication isEqual:p.prior])) p.lost = YES;
    // An unaccounted crossing (or reentry) is not evidence of a clean leave.
    if (p.exited == p.pointerInside) p.lost = YES;
    if (p.lost || p.drag || p.closed) p.prior = nil;
}

// Bits mirrored by the Rust probe. The queue saturation and transition vetoes
// are sticky, so a newer equal ownership sample cannot erase them.
static void focus_snapshot(UnionFocusProbe *p, uint32_t *flags, uint64_t *epoch) {
    BOOL inside = p.pointerInside;
    BOOL owned = p.stage == FocusConfirmed && focus_owns(p);
    UnionFocusStamp stamp;
    *epoch = 0;
    if (p.stage == FocusConfirmed) {
        if (!focus_transition_stamp(p.transitions, &stamp) || stamp.foreign != p.atGesture)
            p.lost = YES;
        else
            *epoch = stamp.epoch;
    }
    *flags = ((p.stage == FocusConfirmed) ? 1U : 0U) | (inside ? 2U : 0U) |
        (owned ? 4U : 0U) | (p.exited ? 8U : 0U) | (p.lost ? 16U : 0U) |
        (p.drag ? 32U : 0U) | (p.closed ? 64U : 0U);
}

// Scoped POD containing content-view logical coordinates, not wire authority.
typedef struct {
    double x, y, boundsX, boundsY, width, height;
    uint32_t flipped, present;
} UnionFocusMotion;

typedef struct {
    NSRect frame, bounds, visible, content;
    BOOL flipped;
} UnionMotionLayout;

static BOOL focus_motion_layout(UnionFocusProbe *p, NSWindow *window, NSView *view, UnionMotionLayout *layout) {
    if (!window || !view || p.window != window || p.content != view ||
        window.contentView != view || view.window != window) return NO;
    *layout = (UnionMotionLayout){ view.frame, view.bounds, view.visibleRect,
                                  window.contentLayoutRect, view.flipped };
    return valid_rect(layout->frame) && valid_rect(layout->bounds) &&
        valid_rect(layout->visible) && valid_rect(layout->content);
}

// B5 ticks report focus independently of the caller's data epoch. An
// episode starts at the first trustworthy confirmed observation in this tick;
// a later matching snapshot cannot erase a veto already observed on the way.
// These veto bits have the same meaning as in the legacy snapshot.
enum { FocusTickLost = 16U, FocusTickDrag = 32U, FocusTickClosed = 64U };
typedef struct {
    BOOL hasEpisode;
    uint64_t epoch;
    uint32_t vetoes;
} UnionFocusLifecycle;

// Both callers keep the probe live; the scalar fence must not own an ARC temporary.
static uint32_t focus_tick_vetoes(UnionFocusProbe * __unsafe_unretained p) {
    return ((p.lost || p.disarmed) ? FocusTickLost : 0U) |
        (p.drag ? FocusTickDrag : 0U) | (p.closed ? FocusTickClosed : 0U);
}

static void focus_observe_lifecycle(UnionFocusProbe *p, UnionFocusLifecycle *tick, NSWindow *boundWindow) {
    const BOOL owned = !tick->vetoes && p.stage == FocusConfirmed && p.app == NSApp && focus_owns(p) &&
        p.window == boundWindow;
    tick->vetoes |= focus_tick_vetoes(p);
    if (tick->vetoes) return;
    if (p.stage != FocusConfirmed) {
        if (tick->hasEpisode) tick->vetoes |= FocusTickLost;
        return;
    }
    const uint64_t atGesture = p.atGesture;
    UnionFocusStamp stamp;
    if (!owned || ![p motionTransitionStamp:&stamp] || stamp.foreign != atGesture ||
        (tick->hasEpisode && stamp.epoch != tick->epoch)) {
        tick->vetoes |= FocusTickLost;
    } else if (!tick->hasEpisode) {
        tick->hasEpisode = YES;
        tick->epoch = stamp.epoch;
    }
}

static BOOL focus_motion_same_layout(UnionFocusProbe *p, NSWindow *window, NSView *view, UnionMotionLayout layout) {
    UnionMotionLayout live;
    return focus_motion_layout(p, window, view, &live) && NSEqualRects(live.frame, layout.frame) &&
        NSEqualRects(live.bounds, layout.bounds) && NSEqualRects(live.visible, layout.visible) &&
        NSEqualRects(live.content, layout.content) && live.flipped == layout.flipped;
}

static BOOL focus_motion_final_layout(UnionFocusProbe *p, NSWindow *window, NSView *view, UnionMotionLayout layout) {
    // Both arguments are live for this observation. End on identity, including
    // the probe's strong owners, in case inspecting layout changed attachment.
    return focus_motion_same_layout(p, window, view, layout) &&
        window.contentView == view && view.window == window && p.window == window && p.content == view;
}

static UnionFocusMotion focus_motion_read(NSEvent *event, NSView *view, UnionMotionLayout layout) {
    NSPoint location = event.locationInWindow;
    // The content layout rect excludes chrome even if the view extends under it.
    if (!isfinite(location.x) || !isfinite(location.y) || !NSMouseInRect(location, layout.content, NO))
        return (UnionFocusMotion){0};
    NSPoint point = [view convertPoint:location fromView:nil];
    if (!isfinite(point.x) || !isfinite(point.y) || !NSMouseInRect(point, layout.visible, layout.flipped) ||
        !NSMouseInRect(point, layout.bounds, layout.flipped)) return (UnionFocusMotion){0};
    return (UnionFocusMotion){ point.x, point.y, layout.bounds.origin.x, layout.bounds.origin.y,
        layout.bounds.size.width, layout.bounds.size.height, layout.flipped ? 1U : 0U, 1U };
}

// Exact physical Left Shift position. Keep the low device bits from the
// already-dequeued event; the independent Shift flag alone has no side.
_Static_assert(kVK_Shift == 0x38 && kVK_RightShift != kVK_Shift, "Left Shift position must match Rust");
_Static_assert((NSEventModifierFlagDeviceIndependentFlagsMask &
               (NX_DEVICELSHIFTKEYMASK | NX_DEVICERSHIFTKEYMASK)) == 0, "retain the side bits");
typedef NS_ENUM(uint32_t, UnionFocusShift) {
    FocusShiftNone = 0, FocusShiftDown = 1, FocusShiftUp = 2, FocusShiftUncertain,
};

static UnionFocusShift focus_shift_read(NSEvent *event, NSWindow *window) {
    if (event.type != NSEventTypeFlagsChanged || event.window != window || event.keyCode != kVK_Shift)
        return FocusShiftNone;
    const NSEventModifierFlags flags = event.modifierFlags;
    const BOOL combined = (flags & NSEventModifierFlagShift) != 0;
    const BOOL left = (flags & NX_DEVICELSHIFTKEYMASK) != 0;
    const BOOL right = (flags & NX_DEVICERSHIFTKEYMASK) != 0;
    if (combined != (left || right)) return FocusShiftUncertain;
    return left ? FocusShiftDown : FocusShiftUp;
}

static int32_t focus_window_pump_tick(void *raw, uint32_t *flags, uint64_t *epoch, BOOL b5,
                                      uint64_t expectedEpoch, UnionFocusMotion *motion, uint32_t *shift) {
    const BOOL clickTick = motion || shift;
    UnionFocusMotion pending = {0};
    UnionFocusShift pendingShift = FocusShiftNone;
    UnionFocusLifecycle lifecycle = {0};
    BOOL motionArmed = NO, shiftArmed = NO;
    BOOL inside, owned, hidden, pressed;
    __unsafe_unretained UnionFocusProbe *owner = (__bridge UnionFocusProbe *)raw;
    {
        // Keep the original identities alive through pump cleanup. Release these
        // owners inside the terminal pool, but keep zeroing identity witnesses.
        __attribute__((objc_precise_lifetime)) NSWindow *boundWindow = nil;
        __attribute__((objc_precise_lifetime)) NSView *motionView = nil;
        __weak NSWindow *boundWindowIdentity = nil;
        __weak NSView *motionViewIdentity = nil;
        UnionMotionLayout layout;
        BOOL sampleFailed = NO;
        @autoreleasepool {
            UnionFocusProbe *p = (__bridge UnionFocusProbe *)raw;
            if (clickTick && p.hover) return -1; // No hover sampling, even while unarmed.
            if (b5) {
                boundWindow = p.window;
                boundWindowIdentity = boundWindow;
                focus_observe_lifecycle(p, &lifecycle, boundWindow);
            }
            if (lifecycle.hasEpisode && lifecycle.epoch == expectedEpoch && !p.exited && !p.windowFailure) {
                shiftArmed = shift && boundWindow;
                if (motion) {
                    // Bind the view and layout before the pump can service changes.
                    motionView = p.content;
                    motionArmed = focus_motion_layout(p, boundWindow, motionView, &layout);
                    if (motionArmed) motionViewIdentity = motionView;
                }
            }
            if (!p.closed) {
                CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0, true);
                [NSApp updateWindows];
                [CATransaction flush];
                unsigned i = 0;
                for (; i < 32 && !p.closed; ++i) {
                    NSEvent *event = [NSApp nextEventMatchingMask:NSEventMaskAny untilDate:NSDate.distantPast
                        inMode:NSDefaultRunLoopMode dequeue:YES];
                    if (!event) break;
                    if (b5) {
                        BOOL ownerLost = NO;
                        const BOOL consumed = focus_consume_local_escape(p, event, &ownerLost);
                        // Ownership loss matters even if the key is not consumed.
                        if (ownerLost && p.stage != FocusIdle) p.lost = YES;
                        if (consumed) {
                            motionArmed = shiftArmed = NO;
                            lifecycle.vetoes |= FocusTickLost;
                            continue;
                        }
                        @try {
                            BOOL ownedMove = NO;
                            if (motionArmed && !lifecycle.vetoes && event.type == NSEventTypeMouseMoved) {
                                // A later move replaces, not queues behind, the previous one.
                                pending = (UnionFocusMotion){0};
                                ownedMove = event.window == boundWindow;
                                if (ownedMove)
                                    motionArmed = focus_motion_same_layout(p, boundWindow, motionView, layout);
                            }
                            focus_observe_lifecycle(p, &lifecycle, boundWindow);
                            if (!lifecycle.vetoes && !p.exited && !p.windowFailure) {
                                if (ownedMove && motionArmed) pending = focus_motion_read(event, motionView, layout);
                                if (shiftArmed) {
                                    UnionFocusShift edge = focus_shift_read(event, boundWindow);
                                    if (edge != FocusShiftNone) {
                                        if (edge == FocusShiftUncertain || pendingShift != FocusShiftNone) {
                                            // A second ordered edge is not replaceable. Stop this
                                            // episode rather than dropping or replaying one edge.
                                            lifecycle.vetoes |= FocusTickLost;
                                            p.lost = YES;
                                        } else pendingShift = edge;
                                    }
                                }
                            }
                        } @catch (NSException *exception) {
                            // Failure to observe or sample must not consume the ordinary event.
                            (void)exception;
                            motionArmed = shiftArmed = NO;
                            sampleFailed = YES;
                        }
                    }
                    focus_event(p, event);
                    [NSApp sendEvent:event];
                    if (b5) {
                        // Once a tracking exit has dispatched, the next dispatch
                        // could conceal a reentry. Never infer it from a move
                        // before a still-queued tracking exit.
                        if (p.exited && p.pointerInside) p.lost = YES;
                        motionArmed = motionArmed && !lifecycle.vetoes && !p.exited &&
                            focus_motion_same_layout(p, boundWindow, motionView, layout);
                        focus_observe_lifecycle(p, &lifecycle, boundWindow);
                    }
                }
                if (i == 32) p.lost = YES;
            }
            if (!p.window.visible) p.closed = YES;
            if (p.windowFailure) return -2;
            BOOL inside = p.pointerInside;
            if (!inside && p.stage == FocusIdle) p.hoverArmed = YES;
            if (b5 && p.stage == FocusConfirmed && inside == p.exited) p.lost = YES;
            focus_check(p);
            if (!p.disarmed && !p.closed && !p.lost && !p.drag) {
                if (p.stage == FocusGesture) {
                    p.stage = FocusRequested;
                    focus_status(p, 1);
                    if (!NSApp.active) [NSApp activate];
                    [p.window makeKeyAndOrderFront:nil];
                } else if (p.stage == FocusRequested && focus_owns(p)) {
                    // Later event-loop turn, after checking interruption above.
                    p.stage = FocusConfirmed;
                }
            }
            if (!b5) { focus_snapshot(p, flags, epoch); return 0; }
            if (sampleFailed) return -2;
            // Take the final in-pump observation before the event pool drains.
            // This is also where an episode first confirmed above is anchored.
            const BOOL pumpInside = p.pointerInside;
            focus_observe_lifecycle(p, &lifecycle, boundWindow);
            if (p.stage == FocusConfirmed && pumpInside == p.exited) lifecycle.vetoes |= FocusTickLost;
        }

        // The B5 event pool and its local ARC owners are gone. Sample
        // AppKit again; this short pool must also drain before the scalar fence.
        @autoreleasepool {
            hidden = !owner.window.visible;
            inside = owner.pointerInside;
            pressed = owner.stage == FocusConfirmed && owner.pressedMouseButtons != 0;
            motionArmed = motionArmed && !lifecycle.vetoes && pending.present &&
                focus_motion_same_layout(owner, boundWindow, motionView, layout);
            motionView = nil;
            if (owner.stage == FocusConfirmed && (!lifecycle.hasEpisode || inside == owner.exited))
                lifecycle.vetoes |= FocusTickLost;
            focus_observe_lifecycle(owner, &lifecycle, boundWindow);
            boundWindow = nil;
        }

        // Terminal disposal can change ownership, pointer state or layout
        // without an observer notification. Preserve earlier vetoes and
        // finish outside both draining pools, with layout checked last.
        inside = owner.pointerInside;
        pressed = pressed || (owner.stage == FocusConfirmed && owner.pressedMouseButtons != 0);
        owned = owner.stage == FocusConfirmed && owner.app == NSApp && focus_owns(owner) &&
            owner.window == boundWindowIdentity;
        motionArmed = motionArmed && focus_motion_final_layout(owner, boundWindowIdentity, motionViewIdentity, layout);
    } // End the weak and precise-strong storage lifetimes before the final fence.

    if (owner.windowFailure) return -2;
    const BOOL confirmed = owner.stage == FocusConfirmed;
    const BOOL exited = owner.exited;
    uint32_t vetoes = lifecycle.vetoes | focus_tick_vetoes(owner) |
        (hidden ? FocusTickClosed : 0U) | (pressed ? FocusTickDrag : 0U);
    const uint64_t atGesture = owner.atGesture;
    // Outside after a tracking exit is coherent. An unexplained crossing or
    // a confirmation not witnessed in the event pool is not.
    if (confirmed != lifecycle.hasEpisode || (confirmed && (!owned || inside == exited))) vetoes |= FocusTickLost;
    UnionFocusStamp stamp;
    if (confirmed && (![owner motionTransitionStamp:&stamp] || stamp.foreign != atGesture ||
        (lifecycle.hasEpisode && stamp.epoch != lifecycle.epoch))) vetoes |= FocusTickLost;
    // A later pump or an effect admission must not recover this handoff.
    // Latch only scalar state here; releasing prior could run more cleanup.
    if (vetoes) owner.lost = YES;
    // Publish only POD from here. A veto clears the epoch and point; a mere
    // layout drop does not revoke focus. The stamp orders this result against
    // observed callbacks, not future WindowServer activity.
    const uint32_t terminalFlags = (confirmed ? 1U : 0U) | (inside ? 2U : 0U) |
        (owned && confirmed && !(vetoes & FocusTickClosed) ? 4U : 0U) | (exited ? 8U : 0U) | vetoes;
    const uint64_t terminalEpoch = lifecycle.hasEpisode && !vetoes ? lifecycle.epoch : 0;
    *flags = terminalFlags;
    *epoch = terminalEpoch;
    if (terminalFlags == 7U && terminalEpoch == expectedEpoch) {
        if (motionArmed) *motion = pending;
        if (shiftArmed) *shift = pendingShift;
    }
    return 0;
}

static int32_t focus_window_pump(void *raw, uint32_t *flags, uint64_t *epoch, BOOL b5,
                                 uint64_t expectedEpoch, UnionFocusMotion *motion, uint32_t *shift) {
    if (![NSThread isMainThread] || !raw || !flags || !epoch) return -1;
    @try {
        int32_t result = -2;
        @try {
            result = focus_window_pump_tick(raw, flags, epoch, b5, expectedEpoch, motion, shift);
        } @finally {
            if (b5 && result == -2) ((__bridge UnionFocusProbe *)raw).lost = YES;
        }
        return result;
    } @catch (NSException *exception) { (void)exception; return -2; }
}

int32_t union_focus_window_pump(void *raw, uint32_t *flags, uint64_t *epoch) {
    return focus_window_pump(raw, flags, epoch, NO, 0, NULL, NULL);
}

int32_t union_focus_window_pump_b5(void *raw, uint32_t *flags, uint64_t *epoch) {
    return focus_window_pump(raw, flags, epoch, YES, 0, NULL, NULL);
}

int32_t union_focus_window_pump_b5_motion(void *raw, uint32_t *flags, uint64_t *epoch,
                                         uint64_t expectedEpoch, UnionFocusMotion *motion) {
    if (!motion) return -1;
    *motion = (UnionFocusMotion){0};
    if (flags) *flags = 0;
    if (epoch) *epoch = 0;
    // Local click observation only: not an acknowledged lease or permission
    // to send input or automatically return to a previous app.
    return focus_window_pump(raw, flags, epoch, YES, expectedEpoch, motion, NULL);
}

int32_t union_focus_window_pump_b5_shift(void *raw, uint32_t *flags, uint64_t *epoch,
                                        uint64_t expectedEpoch, uint32_t *edge) {
    if (!edge) return -1;
    *edge = FocusShiftNone;
    if (flags) *flags = 0;
    if (epoch) *epoch = 0;
    return focus_window_pump(raw, flags, epoch, YES, expectedEpoch, NULL, edge);
}

int32_t union_focus_window_show(void *raw, int32_t state) {
    if (![NSThread isMainThread] || !raw || (state != 2 && state != 4 && state != 5 && state != 6)) return -1;
    @try { @autoreleasepool {
        UnionFocusProbe *p = (__bridge UnionFocusProbe *)raw;
        if (!p.closed) focus_status(p, state);
        return 0;
    }} @catch (NSException *exception) { (void)exception; return -2; }
}

typedef bool (*UnionFocusBeforeDeadline)(const void *);

// ACK publication reports the first rejecting check across the private Rust
// bridge. These codes carry no event payload, app identity or coordinates.
typedef NS_ENUM(int32_t, UnionFocusAdmission) {
    FocusAdmitted = 1,
    FocusIndicatorUnavailable = 2,
    FocusIneligible = 3,
    FocusPendingEvent = 4,
    FocusObserverUncertain = 5,
    FocusDeadlineExpired = 6,
};

static UnionFocusAdmission focus_veto_effect(UnionFocusProbe *p, UnionFocusAdmission reason) {
    p.lost = YES;
    p.prior = nil;
    return reason;
}

static UnionFocusAdmission focus_admit_effect(UnionFocusProbe *p, uint64_t epoch,
                               UnionFocusBeforeDeadline timely, const void *deadline,
                               BOOL returning, NSRunningApplication *target, CALayer *greenLayer) {
    NSApplication *app = p.app;
    if (!app || p.stage != FocusConfirmed || p.closed || p.disarmed || p.lost || p.drag)
        return focus_veto_effect(p, FocusIneligible);
    // The scheduler already services the default mode outside settlement.
    // Here make one expired-deadline, non-dequeuing lookup in that same mode.
    // Any remaining event is ambiguous, including enter/exit with the same
    // final pointer. Never dequeue, skip ahead to another mask, or dispatch.
    if ([app nextEventMatchingMask:NSEventMaskAny untilDate:NSDate.distantPast
                            inMode:NSDefaultRunLoopMode dequeue:NO]) return focus_veto_effect(p, FocusPendingEvent);

    // A lookup can fetch events or service sources. Read effect inputs AFTER
    // it, without a mailbox/transport lock or an active core restore callback.
    BOOL destination = returning ? eligible_prior(target, p.current) :
        greenLayer && p.content.layer == greenLayer;
    BOOL owned = focus_owns(p);
    BOOL inside = p.pointerInside;
    NSUInteger buttons = p.pressedMouseButtons;
    BOOL samePrior = !returning || p.prior == target;
    if (returning) p.prior = nil; // One shot, including on refusal.
    if (!destination || !samePrior || !owned || inside == returning || buttons ||
        p.exited != returning || p.stage != FocusConfirmed || p.closed || p.disarmed ||
        p.lost || p.drag || p.windowFailure) return focus_veto_effect(p, FocusIneligible);

    UnionFocusStamp stamp;
    uint64_t foreign = p.atGesture;
    // Order a successful admission at this snapshot under the same gate as
    // observer entry/publication. No ObjC, AppKit, or Rust callback under it.
    if (!focus_transition_stamp(p.transitions, &stamp) || stamp.epoch != epoch ||
        stamp.foreign != foreign) return focus_veto_effect(p, FocusObserverUncertain);
    // A timely sample now was also timely at the snapshot. This orders the
    // synchronous request, not any future WindowServer effect.
    if (!timely(deadline)) return focus_veto_effect(p, FocusDeadlineExpired);
    return FocusAdmitted;
}

int32_t union_focus_window_confirm_ack(void *raw, uint64_t epoch,
                                       UnionFocusBeforeDeadline timely, const void *deadline) {
    if (![NSThread isMainThread] || !raw || !timely || !deadline) return -1;
    @try { @autoreleasepool {
        UnionFocusProbe *p = (__bridge UnionFocusProbe *)raw;
        NSWindow *window = p.window;
        CALayer *layer = p.content.layer;
        NSColor *green = NSColor.systemGreenColor;
        CGColorRef color = green.CGColor;
        if (!color) return FocusIndicatorUnavailable;
        UnionFocusAdmission admission = focus_admit_effect(p, epoch, timely, deadline, NO, nil, layer);
        if (admission != FocusAdmitted) return admission;
        layer.backgroundColor = color;
        window.title = @"Union Focus Probe — Lease acknowledged (no input)";
        return FocusAdmitted;
    }} @catch (NSException *exception) { (void)exception; return -2; }
}

int32_t union_focus_window_return(void *raw, uint64_t epoch,
                                  UnionFocusBeforeDeadline timely, const void *deadline) {
    if (![NSThread isMainThread] || !raw || !timely || !deadline) return -1;
    @try { @autoreleasepool {
        UnionFocusProbe *p = (__bridge UnionFocusProbe *)raw;
        NSRunningApplication *target = p.prior;
        NSRunningApplication *source = p.current;
        if (focus_admit_effect(p, epoch, timely, deadline, YES, target, nil) != FocusAdmitted) return 0;
        // Non-forcing cooperative activation; this is a request, never proof
        // of a change in the frontmost application.
        return [target activateFromApplication:source options:0] ? 1 : 0;
    }} @catch (NSException *exception) { (void)exception; return -2; }
}

// The UI may remain visible while endpoints drain, but must never start a
// gesture (or turn a late local activation into an episode) in that interval.
int32_t union_focus_window_disarm(void *raw) {
    if (![NSThread isMainThread] || !raw) return -1;
    @try { @autoreleasepool {
        UnionFocusProbe *p = (__bridge UnionFocusProbe *)raw;
        p.disarmed = YES;
        p.prior = nil;
        return 0;
    }} @catch (NSException *exception) { (void)exception; return -2; }
}

int32_t union_focus_window_destroy(void *raw) {
    if (![NSThread isMainThread] || !raw) return -1;
    @try { @autoreleasepool {
        UnionFocusProbe *p = CFBridgingRelease(raw);
        @try { return cleanup_focus(p); }
        @finally { p = nil; }
    }} @catch (NSException *exception) { (void)exception; return -2; }
}

// Fixed-cue viewer attachment, not another window, focus probe or event source.
// This attachment owns the original identities until teardown, including across
// the pump pool's drain. Delegate callbacks are on the AppKit owner thread;
// the own-app resign block can outlive removal but owns only the stopped mailbox.
typedef NS_ENUM(unsigned, UnionViewerTapStage) {
    ViewerTapWaiting, ViewerTapLeftDown, ViewerTapComplete,
};

typedef NS_ENUM(unsigned, UnionViewerClickPressure) {
    ViewerPressureNone, ViewerPressureAnnotated, ViewerPressureStageOne,
    ViewerPressureUpNext, ViewerPressureReleaseNext,
};

typedef NS_ENUM(unsigned, UnionViewerStatus) {
    ViewerStatusActivate, ViewerStatusClick, ViewerStatusReleaseClick, ViewerStatusTap,
    ViewerStatusReleaseShift, ViewerStatusWaitingForHost, ViewerStatusAcknowledged, ViewerStatusStopped,
    ViewerStatusButton, ViewerStatusReleaseButton,
    ViewerStatusButtonRequestPermission, ViewerStatusButtonAwaitDelivery,
};

// V1 shared with the lab scheduler. These observations never feed policy.
typedef enum {
    ButtonVetoWidgetDetached = 1, ButtonVetoOwnerIdentity = 2,
    ButtonVetoWindowClosed = 3, ButtonVetoOwnerSnapshot = 4,
    ButtonVetoResignedKey = 5, ButtonVetoOcclusion = 6, ButtonVetoGeometry = 7,
    ButtonVetoEpoch = 8, ButtonVetoPressModifiers = 9, ButtonVetoReleaseHit = 10,
    ButtonVetoReleaseModifiers = 11, ButtonVetoReleaseSequence = 12,
    ButtonVetoUnexpectedEvent = 13, ButtonVetoForeignEvent = 14,
    ButtonVetoMissingCallback = 15, ButtonVetoDispatchHit = 16,
    ButtonVetoWrongCallback = 17, ButtonVetoEventBudget = 18, ButtonVetoStaleAck = 19,
    ButtonVetoException = 20, ButtonVetoReentrant = 21, ButtonVetoOther = 22,
    ButtonVetoAckClickOrStateMissing = 23, ButtonVetoAckTapIncomplete = 24,
    ButtonVetoAckPendingAppKitEvent = 25, ButtonVetoAckMissingCueOrColor = 26,
    ButtonVetoAckDeadlineBeforePaint = 27, ButtonVetoAckDeadlineAfterPaint = 28,
} UnionButtonVetoReason;

enum { ButtonWaitNotPreowned = 1, ButtonWaitPressMissed = 2 };
enum {
    ButtonSawOwner = 1, ButtonSawPress = 2, ButtonAdmittedPress = 4,
    ButtonDispatchedPress = 8, ButtonSawRelease = 16, ButtonAdmittedRelease = 32,
    ButtonDispatchedRelease = 64, ButtonPublishedIntent = 128, ButtonConfirmedAck = 256,
};
typedef struct {
    uint32_t veto, vetoEvent, observed, wait, waitEvent;
    uint32_t currentEvent; // NSEventType + 1 only after the existing type read.
} UnionButtonTrace;

// An in-view pointer-only control, not NSButton/NSCell tracking. These
// callbacks return immediately; they do not run a nested event loop or action.
@interface UnionViewerButton : NSView
@property(nonatomic, weak) UnionViewerTrial *trial;
@end

@interface UnionViewerTrial : NSObject <NSWindowDelegate> {
@public
    NSWindow *window;
    NSView *view;
    CALayer *cue;
    NSApplication *app;
    UnionFocusTransitions *transitions;
    id resignObserver;
    UnionFocusStamp click;
    BOOL down, clicked, acknowledged;
    UnionViewerTapSource source;
    UnionViewerButton *button;
    // Borrowed only during the existing sendEvent: of the exact dequeued edge.
    NSEvent * __unsafe_unretained buttonEvent;
    NSInteger buttonEventNumber;
    BOOL buttonPumping, buttonSeen, buttonPressedEdge;
    BOOL buttonAuxUpPending;
    UnionButtonTrace buttonTrace;
    UnionViewerTapStage tapStage;
    NSInteger tapClickEventNumber;
    BOOL physicalPumping, tapAuxUpPending;
    UnionViewerClickPressure clickPressure;
    NSTimeInterval releaseTimestamp;
    uint32_t vetoes;
    CATextLayer *statusText;
    UnionViewerStatus statusNext, statusShown;
}
@end
// POD writes only. A callback, a failed later check, or exception cleanup
// may add policy flags but must not replace the first recorded cause.
static void viewer_button_note_veto(UnionViewerTrial * __unsafe_unretained trial,
                                    UnionButtonVetoReason reason) {
    if (trial->source == ViewerTapButton && !trial->buttonTrace.veto) {
        trial->buttonTrace.veto = reason;
        trial->buttonTrace.vetoEvent = trial->buttonTrace.currentEvent;
    }
}

static void viewer_trial_veto(UnionViewerTrial * __unsafe_unretained trial, uint32_t flags,
                              UnionButtonVetoReason reason) {
    viewer_button_note_veto(trial, reason);
    trial->vetoes |= flags;
}

static void viewer_button_wait(UnionViewerTrial * __unsafe_unretained trial, uint32_t reason) {
    if (!trial->vetoes) {
        trial->buttonTrace.wait = reason;
        trial->buttonTrace.waitEvent = trial->buttonTrace.currentEvent;
    }
}

static void viewer_window_change(UnionViewerTrial * __unsafe_unretained trial,
                                 NSNotification *note, UnionButtonVetoReason reason) {
    if (note.object == trial->window && (trial->down || trial->clicked))
        viewer_trial_veto(trial, FocusTickLost, reason);
}

@implementation UnionViewerTrial
- (void)windowWillClose:(NSNotification *)note {
    if (note.object == window) viewer_trial_veto(self, FocusTickClosed, ButtonVetoWindowClosed);
}
- (void)windowDidResignKey:(NSNotification *)note { viewer_window_change(self, note, ButtonVetoResignedKey); }
- (void)windowDidChangeOcclusionState:(NSNotification *)note { viewer_window_change(self, note, ButtonVetoOcclusion); }
- (void)windowDidMove:(NSNotification *)note { viewer_window_change(self, note, ButtonVetoGeometry); }
- (void)windowDidResize:(NSNotification *)note { viewer_window_change(self, note, ButtonVetoGeometry); }
- (void)windowDidChangeScreen:(NSNotification *)note { viewer_window_change(self, note, ButtonVetoGeometry); }
@end

static void viewer_button_record(UnionViewerButton *button, NSEvent *event, BOOL pressed) {
    __unsafe_unretained UnionViewerTrial *owner = button.trial;
    if (!owner || owner->button != button || !owner->buttonEvent || owner->buttonEvent != event || owner->vetoes)
        return;
    // A different callback must not stand in for the admitted edge.
    if (owner->buttonSeen || pressed != owner->buttonPressedEdge) {
        viewer_trial_veto(owner, FocusTickLost, ButtonVetoWrongCallback);
    } else {
        owner->buttonSeen = YES;
        if (owner->source == ViewerTapButton)
            owner->buttonTrace.observed |= pressed ? ButtonDispatchedPress : ButtonDispatchedRelease;
    }
}

@implementation UnionViewerButton
- (BOOL)acceptsFirstMouse:(NSEvent *)event { (void)event; return NO; }
- (BOOL)mouseDownCanMoveWindow { return NO; }
- (void)mouseDown:(NSEvent *)event { viewer_button_record(self, event, YES); }
- (void)mouseUp:(NSEvent *)event { viewer_button_record(self, event, NO); }
- (void)mouseDragged:(NSEvent *)event { (void)event; }
@end

static BOOL attach_viewer_trial(UnionProbeWindow *p, NSApplication *app, UnionViewerTapSource source) {
    NSWindow *window = p.window;
    NSView *view = window.contentView;
    CALayer *cue = view.layer;
    if (p->viewerTrial || !app || !window || window.delegate || !view || view.window != window || !cue)
        return NO;
    UnionViewerTrial *trial = [UnionViewerTrial new];
    UnionFocusTransitions *mailbox = [UnionFocusTransitions new];
    if (!trial || !mailbox) return NO;
    trial->window = window;
    trial->view = view;
    trial->cue = cue;
    trial->app = app;
    trial->transitions = mailbox;
    trial->source = source;
    p->viewerTrial = trial; // Cleanup owns a partially installed attachment too.
    window.delegate = trial;
    trial->resignObserver = [NSNotificationCenter.defaultCenter
        addObserverForName:NSApplicationWillResignActiveNotification object:app queue:nil
        usingBlock:^(NSNotification *note) {
            (void)note;
            if (focus_observer_enter(mailbox)) focus_observer_finish(mailbox, YES);
        }];
    if (!trial->resignObserver) return NO;
    cue.backgroundColor = NSColor.darkGrayColor.CGColor;
    return window.delegate == trial && p.window == window && window.contentView == view &&
        view.window == window && view.layer == cue;
}

static NSString *viewer_status_text(UnionViewerStatus status) {
    switch (status) {
        case ViewerStatusActivate: return @"Activate Union to begin";
        case ViewerStatusClick: return @"Click inside this window";
        case ViewerStatusReleaseClick: return @"Release the click";
        case ViewerStatusTap: return @"Click accepted — press Left Shift once";
        case ViewerStatusReleaseShift: return @"Release Left Shift";
        case ViewerStatusWaitingForHost: return @"Tap received — waiting for Windows";
        case ViewerStatusAcknowledged: return @"Windows granted input permission";
        case ViewerStatusStopped: return @"Input stopped";
        case ViewerStatusButton: return @"Click the lab button once";
        case ViewerStatusReleaseButton: return @"Release the lab button";
        case ViewerStatusButtonRequestPermission: return @"Click accepted — requesting Windows permission";
        case ViewerStatusButtonAwaitDelivery: return @"Permission granted — delivery not yet verified";
    }
    return @"Input stopped";
}

static BOOL install_viewer_trial_status(UnionViewerTrial *trial, NSRect bounds, CGFloat scale) {
    CATextLayer *text = [CATextLayer layer];
    if (!text) return NO;
    trial->statusText = text; // Included in partial-setup teardown.
    text.frame = CGRectMake(NSMinX(bounds) + 16, NSMidY(bounds) - 36,
                            fmax(0, NSWidth(bounds) - 32), 72);
    text.autoresizingMask = kCALayerWidthSizable | kCALayerMinYMargin | kCALayerMaxYMargin;
    text.contentsScale = scale;
    text.fontSize = 18;
    text.wrapped = YES;
    text.alignmentMode = kCAAlignmentCenter;
    text.foregroundColor = NSColor.whiteColor.CGColor;
    text.actions = @{@"string": (id)NSNull.null};
    text.string = viewer_status_text(ViewerStatusActivate);
    [trial->cue addSublayer:text]; // An overlay layer, not an NSView, responder, or event source.
    return text.superlayer == trial->cue;
}

static BOOL install_viewer_trial_button(UnionViewerTrial *trial, CGFloat scale) {
    const NSRect bounds = trial->view.bounds;
    const NSRect frame = NSMakeRect(NSMidX(bounds) - 100, NSMidY(bounds) - 92, 200, 36);
    if (!NSContainsRect(bounds, frame)) return NO;
    UnionViewerButton *button = [[UnionViewerButton alloc] initWithFrame:frame];
    trial->button = button;
    button.trial = trial;
    button.autoresizingMask = NSViewMinXMargin | NSViewMaxXMargin | NSViewMinYMargin | NSViewMaxYMargin;
    button.wantsLayer = YES;
    CALayer *layer = button.layer;
    CATextLayer *label = [CATextLayer layer];
    if (!button || !layer || !label) return NO;
    layer.backgroundColor = NSColor.blackColor.CGColor;
    layer.borderColor = NSColor.whiteColor.CGColor;
    layer.borderWidth = 1;
    layer.cornerRadius = 5;
    label.frame = CGRectInset(button.bounds, 4, 9);
    label.contentsScale = scale;
    label.fontSize = 15;
    label.alignmentMode = kCAAlignmentCenter;
    label.foregroundColor = NSColor.whiteColor.CGColor;
    label.string = @"Send test Shift tap";
    [layer addSublayer:label];
    [trial->view addSubview:button];
    return button.superview == trial->view && button.window == trial->window && label.superlayer == layer;
}

static int32_t detach_viewer_trial(UnionProbeWindow *p) {
    UnionViewerTrial *trial = p->viewerTrial;
    trial->vetoes |= FocusTickClosed;
    focus_observer_stop(trial->transitions);
    int32_t status = 0;
    @try {
        if (trial->resignObserver) [NSNotificationCenter.defaultCenter removeObserver:trial->resignObserver];
    } @catch (NSException *exception) { (void)exception; status = -2; }
    if (!focus_observer_drained(trial->transitions)) status = -3;
    @try {
        if (trial->window.delegate == trial) trial->window.delegate = nil;
    } @catch (NSException *exception) { (void)exception; status = -2; }
    @try {
        trial->button.trial = nil;
        [trial->button removeFromSuperview];
    } @catch (NSException *exception) { (void)exception; status = -2; }
    @try { [trial->statusText removeFromSuperlayer]; }
    @catch (NSException *exception) { (void)exception; status = -2; }
    // Disarm the visible cue independently of orderOut/close (either may fail).
    @try { trial->cue.backgroundColor = NSColor.darkGrayColor.CGColor; }
    @catch (NSException *exception) { (void)exception; status = -2; }
    // A window replaced behind the bridge isn't a valid recipient. Cleanup
    // must still close the exact window we attached, not a replacement.
    p.window = trial->window;
    p->viewerTrial = nil;
    return status;
}

static BOOL viewer_button_attached(UnionViewerTrial * __unsafe_unretained trial);

// No workspace tracking or key-window request. Read only the original viewer
// and app. These identities are owned until detach, not temporaries from a pump.
static BOOL viewer_trial_observe(UnionProbeWindow * __unsafe_unretained p,
                                 UnionViewerTrial * __unsafe_unretained trial) {
    if (trial->source == ViewerTapButton && (trial->down || trial->clicked) && !viewer_button_attached(trial))
        viewer_trial_veto(trial, FocusTickLost, ButtonVetoWidgetDetached);
    NSWindow * __unsafe_unretained window = trial->window;
    NSView * __unsafe_unretained view = trial->view;
    NSApplication * __unsafe_unretained app = trial->app;
    if (p->viewerTrial != trial || p.window != window || window.delegate != trial ||
            window.contentView != view || view.window != window || view.layer != trial->cue || app != NSApp)
        viewer_trial_veto(trial, FocusTickLost, ButtonVetoOwnerIdentity);
    if (!window.visible) viewer_trial_veto(trial, FocusTickClosed, ButtonVetoWindowClosed);
    const BOOL owned = app.active && app.keyWindow == window && window.keyWindow &&
        (window.occlusionState & NSWindowOcclusionStateVisible);
    if (!owned && (trial->down || trial->clicked)) {
        viewer_trial_veto(trial, FocusTickLost, ButtonVetoOwnerSnapshot);
    } else if (p.windowFailure || p.window != window || window.contentView != view ||
            view.window != window || view.layer != trial->cue || window.delegate != trial) {
        viewer_trial_veto(trial, FocusTickLost, ButtonVetoOwnerIdentity);
    }
    if (trial->source == ViewerTapButton && !trial->vetoes) {
        if (owned) trial->buttonTrace.observed |= ButtonSawOwner;
        else viewer_button_wait(trial, ButtonWaitNotPreowned);
    }
    return owned && !trial->vetoes;
}

static BOOL viewer_click_inside(UnionViewerTrial *trial, NSEvent *event) {
    if (event.window != trial->window || event.clickCount != 1) return NO;
    const NSPoint raw = event.locationInWindow;
    const NSPoint local = [trial->view convertPoint:raw fromView:nil];
    return NSMouseInRect(raw, trial->window.contentLayoutRect, NO) &&
        NSMouseInRect(local, trial->view.visibleRect, trial->view.flipped) &&
        NSMouseInRect(local, trial->view.bounds, trial->view.flipped);
}

static BOOL viewer_trial_same_epoch(UnionViewerTrial * __unsafe_unretained trial) {
    UnionFocusStamp stamp;
    return focus_transition_stamp(trial->transitions, &stamp) &&
        stamp.foreign == trial->click.foreign && stamp.epoch == trial->click.epoch;
}

static void viewer_paint_status(UnionViewerTrial * __unsafe_unretained trial) {
    if (!trial->statusText) return;
    // An own-app resign can already be recorded even when AppKit currently
    // reports the same active/key window. Suppress stale guidance without
    // moving or replacing the final authority fence after the pump drains.
    const BOOL stopped = trial->vetoes ||
        ((trial->down || trial->clicked) && !viewer_trial_same_epoch(trial));
    const UnionViewerStatus phase = stopped ? ViewerStatusStopped :
        trial->acknowledged ? (trial->source == ViewerTapButton ? ViewerStatusButtonAwaitDelivery :
                              ViewerStatusAcknowledged) : trial->statusNext;
    if (phase != trial->statusShown) {
        trial->statusText.string = viewer_status_text(phase);
        trial->statusShown = phase;
    }
}

static BOOL viewer_click_shift_clear(NSEvent *event) {
    // Only read the already-dequeued exact click. No global modifier state;
    // a Shift already held at the click cannot seed a tap or a repeat Down.
    return !(event.modifierFlags & (NSEventModifierFlagShift | NX_DEVICELSHIFTKEYMASK | NX_DEVICERSHIFTKEYMASK));
}

static void viewer_trial_tap_edge(UnionViewerTrial *trial, NSEvent *event) {
    if (!trial->clicked || trial->tapStage == ViewerTapComplete ||
            event.window != trial->window || event.keyCode != kVK_Shift) {
        trial->vetoes |= FocusTickLost;
        return;
    }
    // Unlike the held-mode classifier, neither tap edge may carry Right Shift.
    const NSEventModifierFlags flags = event.modifierFlags;
    const BOOL left = (flags & NX_DEVICELSHIFTKEYMASK) != 0;
    if ((flags & NX_DEVICERSHIFTKEYMASK) || left != ((flags & NSEventModifierFlagShift) != 0)) {
        trial->vetoes |= FocusTickLost;
    } else if (trial->tapStage == ViewerTapWaiting && left) {
        trial->tapStage = ViewerTapLeftDown;
    } else if (trial->tapStage == ViewerTapLeftDown && !left) {
        trial->tapStage = ViewerTapComplete;
    } else {
        trial->vetoes |= FocusTickLost;
    }
}

// Only called for one already-dequeued Pressure event in the owned click epoch.
// Mouse association advertises companion events, not a pressure-event device ID.
static BOOL viewer_tap_pressure(UnionViewerTrial *trial, NSEvent *event) {
    if (event.window != trial->window || trial->tapStage != ViewerTapWaiting) return NO;
    if (trial->down && (trial->clickPressure == ViewerPressureAnnotated ||
                       trial->clickPressure == ViewerPressureStageOne)) {
        const NSInteger stage = event.stage;
        if (stage == 1) {
            trial->clickPressure = ViewerPressureStageOne;
            return YES;
        }
        if (stage == 0 && trial->clickPressure == ViewerPressureStageOne) {
            const NSTimeInterval timestamp = event.timestamp;
            if (!isfinite(timestamp) || timestamp <= 0) return NO;
            trial->releaseTimestamp = timestamp;
            trial->clickPressure = ViewerPressureUpNext;
            return YES;
        }
    } else if (trial->clicked && trial->clickPressure == ViewerPressureReleaseNext &&
               event.stage == 0 && event.timestamp == trial->releaseTimestamp) {
        trial->clickPressure = ViewerPressureNone;
        return YES;
    }
    return NO;
}

static BOOL viewer_tap_pressure_mouse_up(UnionViewerTrial *trial, NSEvent *event) {
    const UnionViewerClickPressure pressure = trial->clickPressure;
    trial->clickPressure = ViewerPressureNone;
    if (pressure != ViewerPressureStageOne && pressure != ViewerPressureUpNext) return YES;
    // The SDK describes simultaneous generation, not dequeue order. Match only
    // one adjacent stage-0 to an annotated Up at the same nonzero timestamp.
    const BOOL annotated = (event.associatedEventsMask & NSEventMaskPressure) != 0;
    const NSTimeInterval timestamp = event.timestamp;
    const BOOL canMatch = annotated && isfinite(timestamp) && timestamp > 0;
    if (pressure == ViewerPressureUpNext) return canMatch && timestamp == trial->releaseTimestamp;
    if (canMatch) {
        trial->releaseTimestamp = timestamp;
        trial->clickPressure = ViewerPressureReleaseNext;
    }
    return YES;
}

static void viewer_trial_event(UnionProbeWindow *p, UnionViewerTrial *trial, NSEvent *event,
                               BOOL armed, UnionFocusShift *sample) {
    if (!viewer_trial_observe(p, trial)) return;
    if ((trial->down || trial->clicked) && !viewer_trial_same_epoch(trial)) {
        trial->vetoes |= FocusTickLost;
        return;
    }
    const NSEventType type = event.type;
    if (trial->source) {
        if (trial->clickPressure == ViewerPressureUpNext && type != NSEventTypeLeftMouseUp) {
            trial->vetoes |= FocusTickLost;
            return;
        }
        // Idle turns do not consume the slot; only the very next dequeued
        // event can be the ordinary matching Up. Never stack companions.
        if (trial->tapAuxUpPending && type != NSEventTypeLeftMouseUp) {
            trial->vetoes |= FocusTickLost;
            return;
        }
        if (trial->clickPressure == ViewerPressureReleaseNext && type != NSEventTypePressure)
            trial->clickPressure = ViewerPressureNone; // Including the first Shift edge.
    }
    switch (type) {
        case NSEventTypeLeftMouseDown:
            if (trial->down || trial->clicked) { trial->vetoes |= FocusTickDrag; break; }
            if (viewer_click_inside(trial, event)) {
                if (trial->source && !viewer_click_shift_clear(event)) { trial->vetoes |= FocusTickLost; break; }
                trial->down = focus_transition_stamp(trial->transitions, &trial->click);
                if (!trial->down) trial->vetoes |= FocusTickLost;
                else if (trial->source == ViewerTapPhysical) {
                    // Matching ordinary mouse edges share an event number; this is not source provenance.
                    trial->tapClickEventNumber = event.eventNumber;
                    if (event.associatedEventsMask & NSEventMaskPressure)
                        trial->clickPressure = ViewerPressureAnnotated;
                }
            }
            break;
        case NSEventTypeLeftMouseUp:
            if (trial->down && viewer_click_inside(trial, event)) {
                if (trial->source == ViewerTapPhysical) {
                    if (!viewer_click_shift_clear(event) || event.eventNumber != trial->tapClickEventNumber ||
                            !viewer_tap_pressure_mouse_up(trial, event)) {
                        trial->vetoes |= FocusTickLost;
                        break;
                    }
                    trial->tapAuxUpPending = NO;
                }
                trial->down = NO;
                trial->clicked = YES;
            } else if (trial->down || trial->clicked) trial->vetoes |= FocusTickLost;
            break;
        case NSEventTypePressure:
            if (trial->source && (trial->down || trial->clicked) && !viewer_tap_pressure(trial, event))
                trial->vetoes |= FocusTickLost;
            break;
        case NSEventTypeFlagsChanged:
            if (trial->source) {
                if (trial->down || trial->clicked) viewer_trial_tap_edge(trial, event);
            } else if (trial->clicked) {
                // Before local ACK, even an unseen modifier transition is
                // ambiguous. Don't start an episode with a key already staged.
                if (!armed) { trial->vetoes |= FocusTickLost; break; }
                const UnionFocusShift edge = focus_shift_read(event, trial->window);
                if (*sample || (edge != FocusShiftDown && edge != FocusShiftUp)) trial->vetoes |= FocusTickLost;
                else *sample = edge;
            }
            break;
        case NSEventTypeLeftMouseDragged: case NSEventTypeRightMouseDragged: case NSEventTypeOtherMouseDragged:
        case NSEventTypeRightMouseDown: case NSEventTypeOtherMouseDown:
        case NSEventTypeKeyDown: case NSEventTypeKeyUp: case NSEventTypeScrollWheel:
            if (trial->down || trial->clicked) trial->vetoes |= FocusTickLost;
            break;
        default:
            if (trial->source && (trial->down || trial->clicked)) {
                // The preceding ordinary Down must have finished dispatch before
                // this event can be dequeued. IOLLEvent.h: signed data1 changes
                // primary alone (bit 0), data2 reports none held. This delays a
                // veto, not proof of release or origin; sendEvent: still runs.
                if (trial->source == ViewerTapPhysical && type == NSEventTypeSystemDefined &&
                        trial->down && !trial->clicked && !trial->acknowledged &&
                        trial->tapStage == ViewerTapWaiting && event.subtype == NX_SUBTYPE_AUX_MOUSE_BUTTONS &&
                        event.data1 == 1 && event.data2 == 0) {
                    NSWindow *window = event.window;
                    if (!window || window == trial->window) {
                        if (!trial->vetoes) trial->tapAuxUpPending = YES;
                        break;
                    }
                }
                // Harmless local pointer activity is not a hover policy. Any
                // other unclassified/foreign event is ambiguous for this tap.
                const BOOL pointer = type == NSEventTypeMouseMoved || type == NSEventTypeMouseEntered ||
                    type == NSEventTypeMouseExited || type == NSEventTypeCursorUpdate;
                if (!pointer || event.window != trial->window) trial->vetoes |= FocusTickLost;
            }
            break;
    }
}

static BOOL viewer_button_attached(UnionViewerTrial * __unsafe_unretained trial) {
    UnionViewerButton * __unsafe_unretained button = trial->button;
    return button && button.trial == trial && button.superview == trial->view &&
        button.window == trial->window && !button.hiddenOrHasHiddenAncestor;
}

static BOOL viewer_button_hit(UnionViewerTrial *trial, NSEvent *event) {
    if (!viewer_button_attached(trial) || !viewer_click_inside(trial, event)) return NO;
    // hitTest: takes coordinates in the receiver's superview, NOT its bounds.
    NSView *parent = trial->view.superview;
    const NSPoint raw = event.locationInWindow;
    const NSPoint point = parent ? [parent convertPoint:raw fromView:nil] : raw;
    return [trial->view hitTest:point] == trial->button;
}

// Annotate only a check whose result the original short circuit reached.
static BOOL viewer_trial_check(UnionViewerTrial * __unsafe_unretained trial, BOOL passed,
                               UnionButtonVetoReason reason) {
    if (!passed) viewer_button_note_veto(trial, reason);
    return passed;
}

static void viewer_button_prepare(UnionProbeWindow *p, UnionViewerTrial *trial, NSEvent *event) {
    if (!viewer_trial_observe(p, trial)) return;
    if ((trial->down || trial->clicked) && !viewer_trial_same_epoch(trial)) {
        viewer_trial_veto(trial, FocusTickLost, ButtonVetoEpoch);
        return;
    }
    const NSEventType type = event.type;
    trial->buttonTrace.currentEvent = (uint32_t)type + 1;
    if (type == NSEventTypeLeftMouseDown) trial->buttonTrace.observed |= ButtonSawPress;
    if (type == NSEventTypeLeftMouseUp) trial->buttonTrace.observed |= ButtonSawRelease;
    // Empty turns don't consume this deferral; the next dequeued event must
    // be the ordinary matching Up, not even otherwise harmless pointer activity.
    if (trial->buttonAuxUpPending && type != NSEventTypeLeftMouseUp) {
        viewer_trial_veto(trial, FocusTickLost, ButtonVetoUnexpectedEvent);
        return;
    }
    if (type == NSEventTypeLeftMouseDown && !trial->down && !trial->clicked) {
        const BOOL stamped = focus_transition_stamp(trial->transitions, &trial->click);
        if (!viewer_button_hit(trial, event)) {
            viewer_button_wait(trial, ButtonWaitPressMissed);
            return;
        }
        if (!viewer_trial_observe(p, trial)) return;
        if (!viewer_trial_check(trial, stamped, ButtonVetoEpoch) ||
                !viewer_trial_check(trial, viewer_click_shift_clear(event), ButtonVetoPressModifiers) ||
                !viewer_trial_check(trial, viewer_trial_same_epoch(trial), ButtonVetoEpoch)) {
            trial->vetoes |= FocusTickLost;
            return;
        }
        trial->buttonEventNumber = event.eventNumber;
        trial->down = YES;
        trial->buttonPressedEdge = YES;
        trial->buttonTrace.observed |= ButtonAdmittedPress;
    } else if (type == NSEventTypeLeftMouseUp && trial->down) {
        if (!viewer_trial_check(trial, viewer_button_hit(trial, event), ButtonVetoReleaseHit) ||
                !viewer_trial_check(trial, viewer_click_shift_clear(event), ButtonVetoReleaseModifiers) ||
                !viewer_trial_check(trial, event.eventNumber == trial->buttonEventNumber, ButtonVetoReleaseSequence) ||
                !viewer_trial_observe(p, trial) ||
                !viewer_trial_check(trial, viewer_trial_same_epoch(trial), ButtonVetoEpoch)) {
            viewer_trial_veto(trial, FocusTickLost, ButtonVetoOther);
            return;
        }
        trial->buttonAuxUpPending = NO;
        trial->buttonPressedEdge = NO;
        trial->buttonTrace.observed |= ButtonAdmittedRelease;
    } else {
        // Only after the owned Down's successful dispatch. Per IOLLEvent.h,
        // data1 is the changed mask (bit 0 is primary) and data2 is current.
        // This exact shape delays a veto; it proves neither release nor origin.
        if (type == NSEventTypeSystemDefined && trial->down && !trial->clicked && !trial->acknowledged &&
                trial->buttonPressedEdge && trial->buttonSeen) {
            @try {
                if (event.subtype == NX_SUBTYPE_AUX_MOUSE_BUTTONS && event.data1 == 1 && event.data2 == 0) {
                    NSWindow *window = event.window;
                    if (!window || window == trial->window) {
                        if (!trial->vetoes) trial->buttonAuxUpPending = YES;
                        return; // Ordinary dispatch, but no button callback is armed.
                    }
                }
            } @catch (NSException *exception) {
                (void)exception;
                viewer_trial_veto(trial, FocusTickLost, ButtonVetoException);
                return; // A bad getter vetoes without skipping ordinary dispatch.
            }
        }
        if (trial->down || trial->clicked) {
            const BOOL harmless = type == NSEventTypeMouseMoved || type == NSEventTypeMouseEntered ||
                type == NSEventTypeMouseExited || type == NSEventTypeCursorUpdate || type == NSEventTypePressure;
            if (!harmless) viewer_trial_veto(trial, FocusTickLost, ButtonVetoUnexpectedEvent);
            else if (event.window != trial->window) viewer_trial_veto(trial, FocusTickLost, ButtonVetoForeignEvent);
        }
        return;
    }
    trial->buttonSeen = NO;
    trial->buttonEvent = event;
}

static void viewer_button_dispatched(UnionProbeWindow *p, UnionViewerTrial *trial, NSEvent *event) {
    if (!viewer_trial_observe(p, trial) ||
            !viewer_trial_check(trial, trial->buttonSeen, ButtonVetoMissingCallback) ||
            !viewer_trial_check(trial, viewer_button_hit(trial, event), ButtonVetoDispatchHit) ||
            !viewer_trial_observe(p, trial) ||
            !viewer_trial_check(trial, viewer_trial_same_epoch(trial), ButtonVetoEpoch)) {
        viewer_trial_veto(trial, FocusTickLost, ButtonVetoOther);
    } else if (!trial->buttonPressedEdge) {
        trial->down = NO;
        trial->clicked = YES;
        trial->tapStage = ViewerTapComplete;
    }
}

#include "image_input.h"

static int32_t window_pump_result(UnionProbeWindow *p) {
    if (p.windowFailure) return p.windowFailure;
    // Only a deliberate app viewer close is the launcher's Disconnect.
    if (p.closeRequested) return p.launched ? -5 : -2;
    return p.window.visible || (p.display && p.display->minimized) ? 0 : -2;
}

static int32_t window_pump_tick(UnionProbeWindow * __unsafe_unretained p,
        UnionViewerTrial * __unsafe_unretained trial, BOOL armed, UnionFocusShift *sample) {
    @autoreleasepool { @try {
        // The single viewer event loop. The trial observes only these exact
        // dequeued events; all ordinary events still go through sendEvent:.
        unsigned i = 0;
        for (; i < 32 && !p.closeRequested; ++i) {
            NSEvent *event = [NSApp nextEventMatchingMask:NSEventMaskAny untilDate:[NSDate distantPast]
                inMode:NSDefaultRunLoopMode dequeue:YES];
            if (p.closeRequested) return window_pump_result(p);
            if (!event) {
                if (trial) (void)viewer_trial_observe(p, trial);
                break;
            }
            if (p->imageInput) {
                [p->imageInput sample];
                if (![p->imageInput dispatch:event]) [NSApp sendEvent:event];
                [p->imageInput sample];
            } else if (trial && trial->source == ViewerTapButton) {
                viewer_button_prepare(p, trial, event);
                const BOOL dispatchedEdge = trial->buttonEvent != nil;
                @try { [NSApp sendEvent:event]; }
                @finally { trial->buttonEvent = nil; }
                if (dispatchedEdge) viewer_button_dispatched(p, trial, event);
            } else {
                if (trial) {
                    @try { viewer_trial_event(p, trial, event, armed, sample); }
                    @catch (NSException *exception) { (void)exception; trial->vetoes |= FocusTickLost; }
                }
                [NSApp sendEvent:event];
            }
            if (trial) {
                (void)viewer_trial_observe(p, trial);
                if (trial->source == ViewerTapButton) trial->buttonTrace.currentEvent = 0;
            }
        }
        if (p.closeRequested) return window_pump_result(p);
        if (trial && i == 32) viewer_trial_veto(trial, FocusTickLost, ButtonVetoEventBudget);
        if (p->imageInput) {
            UnionImageInput *input = p->imageInput;
            if (i == 32 && input->focus.phase == ImageReturning) [input invalidate];
            // Yield at the scheduling limit, but don't treat 32 neutral
            // movements as a veto. Require an empty dequeue before rearm.
            input->drainPending = i == 32 && (input->focus.phase == ImageWaiting || input->resuming);
        }
        // The stream scheduler does not call NSApplication.run. Give main
        // run-loop sources a non-waiting turn outside the presentation fence.
        if (p.stream) CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0, true);
        [NSApp updateWindows];
        if (trial) viewer_paint_status(trial);
        [p.display refresh];
        [CATransaction flush];
        if (trial) (void)viewer_trial_observe(p, trial);
        const int32_t result = window_pump_result(p);
        if (trial && result)
            viewer_button_note_veto(trial, result == -2 ? ButtonVetoWindowClosed : ButtonVetoOwnerIdentity);
        return result;
    } @catch (NSException *exception) {
        // Attribute an exception where caught, before any pool disposal can
        // produce a different veto. The outer FFI guard still owns policy.
        (void)exception;
        if (trial) viewer_button_note_veto(trial, ButtonVetoException);
        @throw;
    }}
}

int32_t union_window_pump(void *raw) {
    if (![NSThread isMainThread]) return -1;
    @try {
        __unsafe_unretained UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
        if (!p || p->viewerTrial || p->imageInput) return -4; // Never mix pump modes.
        return window_pump_tick(p, nil, NO, NULL);
    } @catch (NSException *exception) { (void)exception; return -4; }
}

// No event dispatch between the final renderer/deadline check and reveal.
int32_t union_input_window_reveal(void *raw, uint8_t mode,
                                  UnionFocusBeforeDeadline timely, const void *deadline) {
    if (![NSThread isMainThread] || !raw || !timely || !deadline) return -1;
    @try { @autoreleasepool {
        UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
        UnionImageInput *input = p->imageInput;
        if (!input || !input->desktopMask || p.windowFailure) return -4;
        if (!input->matched || input->awaitingSource || input->transitioning || input->minimized ||
            input->layout.mode != mode || ![input pictureLayer] || !timely(deadline)) return 0;
        [input revealDesktop];
        [CATransaction flush];
        input->shownAt = NSProcessInfo.processInfo.systemUptime;
        input->showing = YES;
        [input reconcileHeldKeys];
        [input sample];
        // Only an already-focused, neutral, unobscured image may take a
        // new motion gesture. Never renew the pre-switch grant on reveal.
        input->awaitingDesktopEntry = input->focus.phase == ImageClickable;
        return 1;
    }} @catch (NSException *exception) { (void)exception; return -4; }
}

// A pasteboard provider can take time and service AppKit after the batch
// was copied out. Recheck ownership without dispatching another event.
bool union_input_window_still_owned(void *raw, uint64_t episode) {
    if (![NSThread isMainThread] || !raw || !episode) return false;
    @try {
        __unsafe_unretained UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
        __unsafe_unretained UnionImageInput *input = p->imageInput;
        if (!input || p.closeRequested) return false;
        @autoreleasepool { [input sample]; }
        UnionFocusStamp stamp;
        return input->focus.phase == ImageOwned && input->ready == episode &&
               input->focus.episode == episode && focus_transition_stamp(input->mailbox, &stamp) &&
               stamp.epoch == input->focus.stamp.epoch;
    } @catch (NSException *exception) { return false; }
}

int32_t union_input_window_pump(void *raw, int32_t showing, uint64_t ready,
                                uint64_t restore, uint8_t cursor, ImageBatch *out) {
    if (![NSThread isMainThread] || !raw || !out) return -1;
    @try {
        __unsafe_unretained UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
        __unsafe_unretained UnionImageInput *input = p->imageInput;
        if (!input || p->viewerTrial) return -1;
        // Defer the local launch until the previous cut has returned to
        // Rust for clipboard suspension and lease release. No connection
        // arguments, credentials, launch callbacks or automatic re-entry.
        if (input->openMoonlightPending && input->handoffReported) {
            input->openMoonlightPending = NO;
            if (input->handoffNotice && !p.closeRequested && p.liveMenu && NSApp.active) {
                @autoreleasepool { [input openMoonlight]; }
            }
        }
        input->batch = (ImageBatch){.pauseCut = input->handoffNotice != nil};
        // DesktopPaused (4) is not a neutral picture gap. Keep the cover
        // through unavailable/restart turns and drain even the first Fresh
        // turn behind it. No old ACK, return or hover can cross this fence.
        if (showing == 4 || showing == 5 || input->desktopMask) {
            if (!input->desktopMask) {
                @autoreleasepool {
                    input->showing = input->waitingForPicture = input->waitingForRestart = NO;
                    input->pausePointKnown = input->scrolling = NO;
                    input->residueX = input->residueY = 0;
                    [input invalidate]; // Preserve an explicit Escape pause and the episode counter.
                    if (![input coverDesktop]) return -4;
                    [CATransaction flush];
                }
            }
            // Preview changes compositing only. No input or clipboard can
            // cross until union_input_window_reveal commits an observation.
            [input previewDesktop:showing == 5];
            int32_t result = window_pump_tick(p, nil, NO, NULL);
            if (result) return result;
            input->handoffReported = input->batch.pauseCut != 0;
            input->batch.keyWindowLosses = input->keyWindowLosses;
            *out = input->batch;
            return 0;
        }
        if (showing == 1 && (!input->showing || input->waitingForPicture))
            input->shownAt = NSProcessInfo.processInfo.systemUptime;
        input->showing = showing != 0;
        input->waitingForRestart = showing == 3;
        input->waitingForPicture = showing == 2 || input->waitingForRestart;
        @autoreleasepool {
            [p.display refresh];
            BOOL newlyReady = ready && ready != input->ready;
            if (newlyReady && !input->resuming) input->armedAt = NSProcessInfo.processInfo.systemUptime;
            if (input->waitingForPicture) {
                [input waitForPicture];
            } else if (!ready && input->ready && input->ready == input->focus.episode &&
                       input->focus.phase == ImageOwned) [input invalidate];
            input->ready = ready;
            [input sample];
            // First ACK turn drains pre-grant events with the veto intact.
            // Only the following turn may paint green and take a new timestamp.
            BOOL activatingResume = input->resuming && !newlyReady && !input->drainPending;
            BOOL active = (!input->resuming || activatingResume) &&
                input->focus.phase == ImageOwned && ready == input->focus.episode;
            input->view.acceptingKeys = active;
            [input updateCursor:active ? cursor : 0];
            if (active && newlyReady) {
                ImagePoint point = [input point:[input->window convertPointFromScreen:NSEvent.mouseLocation]];
                if (point.hit) [input append:(ImageEvent){.kind = 6, .x = point.x, .y = point.y}];
                else [input invalidate];
            }
            BOOL waiting = input->focus.phase == ImageWaiting || input->resuming ||
                (input->awaitingDesktopEntry && input->focus.phase == ImageClickable);
            CGFloat border = (active || waiting) ? 2 : 0;
            // The video itself may extend past every window edge in 1:1.
            CALayer *cue = input->view.layer;
            if (cue.borderWidth != border) cue.borderWidth = border;
            if (border) {
                // A Windows cursor mismatch is advisory. Never drop a held
                // release or manufacture a focus change from a cursor hint.
                NSColor *granted = cursor == 7 ? NSColor.systemRedColor : NSColor.systemGreenColor;
                CGColorRef color = (active ? granted : NSColor.systemOrangeColor).CGColor;
                if (!CGColorEqualToColor(cue.borderColor, color)) cue.borderColor = color;
            }
            if (active && activatingResume) {
                [CATransaction flush];
                input->armedAt = NSProcessInfo.processInfo.systemUptime;
                input->resumedEpisode = ready;
                input->resuming = NO;
            }
        }
        int32_t result = window_pump_tick(p, nil, NO, NULL);
        if (result) return result;
        @autoreleasepool { [input sample]; }
        // The event and terminal pools can each release an object which
        // changes focus, geometry, or the pointer without advancing the mailbox.
        [input sample];
        if (restore && input->focus.phase == ImageReturning && restore == input->focus.episode) {
            @autoreleasepool {
                NSRunningApplication *target = input->prior;
                BOOL allowed = image_return_eligible(input, restore, target);
                if (allowed) {
                    [NSApp yieldActivationToApplication:target];
                    allowed = image_return_eligible(input, restore, target);
                }
                [input invalidate]; // Consume once even on refusal.
                if (allowed) {
                    input->batch.restoreAttempted = 1;
                    input->batch.restoreRequested = [target activateFromApplication:input->current options:0] ? 1 : 0;
                }
            }
        }
        // Recheck after both autorelease pools. Never expose the old batch
        // after resign, layout change, close or a workspace callback.
        UnionFocusStamp stamp;
        if (!focus_transition_stamp(input->mailbox, &stamp) ||
            ((input->focus.phase == ImageOwned || input->focus.phase == ImageReturning ||
              input->focus.phase == ImageWaiting) &&
             stamp.epoch != input->focus.stamp.epoch))
            [input invalidate];
        if (showing == 1 && !input->drainPending && image_resume(&input->focus)) {
            input->resuming = YES;
            input->resumedEpisode = input->focus.episode;
            input->batch.resumed = 1;
        }
        if (input->focus.phase == ImageOwned) {
            input->batch.owned = input->focus.episode;
            input->batch.hasPrior = input->prior != nil;
        } else {
            input->batch.count = 0;
            if (input->focus.phase == ImageReturning) input->batch.returning = input->focus.episode;
            if (input->focus.phase == ImageWaiting) input->batch.waiting = input->focus.episode;
        }
        input->handoffReported = input->batch.pauseCut != 0;
        input->batch.keyWindowLosses = input->keyWindowLosses;
        *out = input->batch;
        return 0;
    } @catch (NSException *e) { (void)e; return -4; }
}

// Use the checked focus mailbox fence after the viewer pump has returned and
// drained its pool. No temporary view/window retain spans this fence: the sole
// owner holds the attachment and immutable identities through the whole call.
static int32_t viewer_trial_tick(UnionProbeWindow * __unsafe_unretained p,
        UnionViewerTrial * __unsafe_unretained trial, const uint64_t *ackEpoch,
        uint32_t *flags, uint64_t *epoch, uint32_t *edge, uint32_t *tapReady) {
    BOOL owned = viewer_trial_observe(p, trial);
    if (trial->source && (trial->acknowledged ? (!ackEpoch || *ackEpoch != trial->click.epoch) : ackEpoch != NULL))
        viewer_trial_veto(trial, FocusTickLost, ButtonVetoStaleAck);
    const BOOL armed = !trial->source && owned && trial->clicked && trial->acknowledged && ackEpoch &&
        *ackEpoch == trial->click.epoch && viewer_trial_same_epoch(trial);
    UnionFocusShift sample = FocusShiftNone;
    if (!(trial->vetoes & FocusTickClosed)) {
        switch (window_pump_tick(p, trial, armed, &sample)) {
            case 0: break;
            case -2: viewer_trial_veto(trial, FocusTickClosed, ButtonVetoWindowClosed); break;
            default: return -4;
        }
    }
    owned = viewer_trial_observe(p, trial);
    if ((trial->down || trial->clicked) && !viewer_trial_same_epoch(trial))
        viewer_trial_veto(trial, FocusTickLost, ButtonVetoEpoch);
    // POD only from the last mailbox fence through publication and return.
    if (trial->source && !trial->vetoes) {
        // Render on the next existing pump turn. Never advertise a click/tap
        // from inside event dispatch or call a status setter past this fence.
        if (!owned) trial->statusNext = ViewerStatusActivate;
        else if (!trial->clicked && trial->source == ViewerTapButton)
            trial->statusNext = trial->down ? ViewerStatusReleaseButton : ViewerStatusButton;
        else if (!trial->clicked) trial->statusNext = trial->down ? ViewerStatusReleaseClick : ViewerStatusClick;
        else if (trial->tapStage == ViewerTapLeftDown) trial->statusNext = ViewerStatusReleaseShift;
        else if (trial->tapStage == ViewerTapComplete) trial->statusNext =
            trial->source == ViewerTapButton ? ViewerStatusButtonRequestPermission : ViewerStatusWaitingForHost;
        else trial->statusNext = ViewerStatusTap;
    }
    *flags = trial->vetoes;
    if (owned && trial->clicked && !trial->vetoes) {
        *flags = 7; // Valid exact viewer click owner; no ongoing pointer/hover policy.
        *epoch = trial->click.epoch;
        if (armed) *edge = sample;
        if (trial->source && trial->tapStage == ViewerTapComplete) {
            *tapReady = trial->source;
            if (trial->source == ViewerTapButton) trial->buttonTrace.observed |= ButtonPublishedIntent;
        }
    }
    return 0;
}

int32_t union_window_trial_pump(void *raw, const uint64_t *ackEpoch,
        uint32_t *flags, uint64_t *epoch, uint32_t *edge, uint32_t *tapReady) {
    if (!flags || !epoch || !edge || !tapReady) return -1;
    *flags = 0; *epoch = 0; *edge = 0; *tapReady = 0;
    if (![NSThread isMainThread] || !raw) return -1;
    __unsafe_unretained UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
    __unsafe_unretained UnionViewerTrial *trial = p->viewerTrial;
    if (!trial) return -1;
    const BOOL buttonMode = trial->source == ViewerTapButton;
    const BOOL physicalMode = trial->source == ViewerTapPhysical;
    if ((buttonMode && trial->buttonPumping) || (physicalMode && trial->physicalPumping)) {
        viewer_trial_veto(trial, FocusTickLost, ButtonVetoReentrant);
        return -4;
    }
    if (buttonMode) trial->buttonPumping = YES;
    // Serialize the full opt-in physical turn, even before Down. A nested
    // turn must not admit Down and release the fence under an active caller.
    if (physicalMode) trial->physicalPumping = YES;
    @try { return viewer_trial_tick(p, trial, ackEpoch, flags, epoch, edge, tapReady); }
    @catch (NSException *exception) {
        (void)exception;
        viewer_trial_veto(trial, FocusTickLost, ButtonVetoException);
        return -4;
    } @finally {
        if (buttonMode) {
            trial->buttonTrace.currentEvent = 0;
            trial->buttonPumping = NO;
        }
        if (physicalMode) trial->physicalPumping = NO;
    }
}

int32_t union_window_trial_button_trace(void *raw, uint32_t *words, size_t count) {
    if (![NSThread isMainThread] || !words || count != 8 || !raw || raw != liveButtonTraceOwner) return -1;
    __unsafe_unretained UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
    __unsafe_unretained UnionViewerTrial *trial = p->viewerTrial;
    if (!trial || trial->source != ViewerTapButton) return -1;
    const UnionButtonTrace trace = trial->buttonTrace;
    words[0] = 1;
    words[1] = trial->source;
    words[2] = trace.veto;
    words[3] = trace.vetoEvent;
    words[4] = trace.observed;
    words[5] = trial->vetoes;
    words[6] = trace.wait;
    words[7] = trace.waitEvent;
    return 0;
}

static BOOL viewer_paint_ack(UnionProbeWindow *p, UnionViewerTrial *trial, uint64_t epoch,
                            UnionFocusBeforeDeadline timely, const void *deadline) {
    @autoreleasepool { @try {
        if (!viewer_trial_check(trial, trial->clicked && !trial->acknowledged, ButtonVetoAckClickOrStateMissing) ||
                !viewer_trial_check(trial, trial->click.epoch == epoch, ButtonVetoStaleAck) ||
                !viewer_trial_check(trial, !trial->source || trial->tapStage == ViewerTapComplete, ButtonVetoAckTapIncomplete) ||
                !viewer_trial_observe(p, trial)) return NO;
        // Same expired, non-dequeuing pre-effect check as focus admission; no
        // dispatch or second turn. A pending event is not a blank cue window.
        if ([trial->app nextEventMatchingMask:NSEventMaskAny untilDate:NSDate.distantPast
                inMode:NSDefaultRunLoopMode dequeue:NO]) {
            viewer_button_note_veto(trial, ButtonVetoAckPendingAppKitEvent); // Type was not read.
            return NO;
        }
        CALayer *layer = trial->cue;
        // A button lease ACK grants permission to send, not native delivery.
        NSColor *ackColor = trial->source == ViewerTapButton ? NSColor.systemBlueColor : NSColor.systemGreenColor;
        CGColorRef color = ackColor.CGColor;
        if (!viewer_trial_check(trial, layer && color, ButtonVetoAckMissingCueOrColor) || !viewer_trial_observe(p, trial) ||
                !viewer_trial_check(trial, viewer_trial_same_epoch(trial), ButtonVetoEpoch) ||
                !viewer_trial_check(trial, timely(deadline), ButtonVetoAckDeadlineBeforePaint)) return NO;
        layer.backgroundColor = color;
        return YES;
    } @catch (NSException *exception) {
        (void)exception;
        viewer_button_note_veto(trial, ButtonVetoException);
        @throw;
    }}
}

int32_t union_window_trial_confirm(void *raw, uint64_t epoch,
        UnionFocusBeforeDeadline timely, const void *deadline) {
    if (![NSThread isMainThread] || !raw || !timely || !deadline) return -1;
    __unsafe_unretained UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
    __unsafe_unretained UnionViewerTrial *trial = p->viewerTrial;
    if (!trial) return -1;
    @try {
        if (viewer_paint_ack(p, trial, epoch, timely, deadline) &&
                viewer_trial_observe(p, trial) &&
                viewer_trial_check(trial, viewer_trial_same_epoch(trial), ButtonVetoEpoch)) {
            if (timely(deadline)) {
                trial->acknowledged = YES;
                if (trial->source == ViewerTapButton) trial->buttonTrace.observed |= ButtonConfirmedAck;
                return FocusAdmitted;
            }
            viewer_button_note_veto(trial, ButtonVetoAckDeadlineAfterPaint);
        }
        viewer_trial_veto(trial, FocusTickLost, ButtonVetoOther);
        return FocusIneligible; // Rust stops and closes on any failure, including a partial paint.
    } @catch (NSException *exception) {
        (void)exception;
        viewer_trial_veto(trial, FocusTickLost, ButtonVetoException);
        return -4;
    }
}

static BOOL renderer_failed(AVSampleBufferVideoRenderer *renderer) {
    return !renderer || renderer.status == AVQueuedSampleBufferRenderingStatusFailed ||
           renderer.requiresFlushToResumeDecoding;
}

// Non-reentrant renderer calls: no event dispatch, window updates or CATransaction flush.
int32_t union_window_observe(void *raw, PictureStamp *displayed_image) {
    if (![NSThread isMainThread]) return -1;
    *displayed_image = (PictureStamp){0};
    @try { @autoreleasepool {
        UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
        if (p.removal) return -3;
        UnionDisplay *display = p.display;
        if (display && display->layout.mode == DisplaySharp) {
            *displayed_image = [display->sharp observation];
            display->matched = displayed_image->number != 0;
            return display->matched ? AVQueuedSampleBufferRenderingStatusRendering :
                                      AVQueuedSampleBufferRenderingStatusUnknown;
        }
        AVSampleBufferVideoRenderer *renderer = p.layer.sampleBufferRenderer;
        if (renderer_failed(renderer)) return -3;
        CVPixelBufferRef image = [renderer copyDisplayedPixelBuffer];
        if (display) display->matched = NO;
        if (image) {
            if (!display) displayed_image->number = 1; // Fixture/lab presence only.
            else if (display->layout.source.width &&
                     CVPixelBufferGetPixelFormatType(image) == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange &&
                     CGSizeEqualToSize(CVImageBufferGetCleanRect(image).size, display->layout.source)) {
                *displayed_image = [display stampForBuffer:image];
                display->matched = displayed_image->number != 0;
            }
            CVPixelBufferRelease(image);
        }
        AVQueuedSampleBufferRenderingStatus status = renderer.status;
        if (p.stream && (status == AVQueuedSampleBufferRenderingStatusFailed ||
                         renderer.requiresFlushToResumeDecoding)) return -3;
        return (int32_t)status;
    }} @catch (NSException *exception) { (void)exception; return -4; }
}

int32_t union_window_poll(void *raw, int32_t *displayed_image) {
    *displayed_image = 0;
    int32_t result = union_window_pump(raw);
    if (result) return result;
    PictureStamp stamp = {0};
    result = union_window_observe(raw, &stamp);
    *displayed_image = stamp.number != 0;
    return result;
}

// 1 pending, 0 finished, negative error. Completion owns only its atomic flag,
// never a renderer/window owner, Rust pointer or thread-affine reference.
int32_t union_window_stream_flush(void *raw) {
    if (![NSThread isMainThread]) return -1;
    @try { @autoreleasepool {
        UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
        AVSampleBufferVideoRenderer *renderer = p.layer.sampleBufferRenderer;
        if (!p.stream || renderer_failed(renderer)) return -3;
        [p.display clearSubmissions];
        if (p->imageInput) [p.display retireSource];
        if (p.display && p.display->sharp) {
            [p.display->sharp detach];
            if (![p.display->sharp discardUntil:DISPATCH_TIME_NOW]) return 1;
        }
        UnionImageRemoval *removal = p.removal;
        if (!removal) {
            removal = [UnionImageRemoval new];
            if (!removal) return -3;
            p.removal = removal;
            if (!p->imageInput) [p.display setSource:NSZeroSize];
            [renderer flushWithRemovalOfDisplayedImage:YES completionHandler:^{
                atomic_store_explicit(&removal->completed, true, memory_order_release);
            }];
            return 1;
        }
        if (!atomic_load_explicit(&removal->completed, memory_order_acquire)) return 1;
        p.removal = nil;
        return 0;
    }} @catch (NSException *exception) { (void)exception; return -4; }
}

int32_t union_window_enqueue(void *raw, void *image, int64_t pts, int32_t ptsScale,
                             int64_t duration, int32_t durationScale, PictureStamp stamp, uint8_t *mode) {
    if (![NSThread isMainThread] || !image || !mode || ptsScale <= 0 || duration <= 0 || durationScale <= 0) return -1;
    CMVideoFormatDescriptionRef format = NULL;
    CMSampleBufferRef sample = NULL;
    @try { @autoreleasepool {
        UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
        if (p.removal) return -3;
        UnionDisplay *display = p.display;
        *mode = display ? (uint8_t)display->layout.mode : DisplayFit;
        stamp.mode = *mode;
        if (display) {
            // Dimensions are fixed within a generation. Keep the original
            // checked aperture, never infer host coordinates from scaled RGB.
            CGSize pixels = CVImageBufferGetCleanRect(image).size;
            CGSize aspect = CVImageBufferGetDisplaySize(image);
            if (!(pixels.width > 0 && pixels.width <= 3840 && pixels.height > 0 && pixels.height <= 2160 &&
                  trunc(pixels.width) == pixels.width && trunc(pixels.height) == pixels.height &&
                  aspect.width > 0 && aspect.height > 0 &&
                  aspect.width * pixels.height == aspect.height * pixels.width)) return -3;
            if (display->awaitingSource || !display->layout.source.width) [display setSource:pixels];
            else if (!CGSizeEqualToSize(display->layout.source, pixels)) return -3;
            if (display->layout.mode == DisplaySharp) {
                // The next AppKit turn attaches the surface for a new source.
                if (!display->sharp.surface) return 1;
                return [display->sharp poll:image stamp:stamp];
            }
        }
        AVSampleBufferVideoRenderer *renderer = p.layer.sampleBufferRenderer;
        if (p.stream && renderer_failed(renderer)) return -3;
        if (!renderer.readyForMoreMediaData) return 1;
        OSStatus status = CMVideoFormatDescriptionCreateForImageBuffer(kCFAllocatorDefault, image, &format);
        if (status != noErr) return status > 0 ? -2 : status;
        CMSampleTimingInfo timing = { CMTimeMake(duration, durationScale), CMTimeMake(pts, ptsScale), kCMTimeInvalid };
        status = CMSampleBufferCreateReadyWithImageBuffer(kCFAllocatorDefault, image, format, &timing, &sample);
        if (status != noErr) return status > 0 ? -2 : status;
        CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, true);
        if (!attachments || CFArrayGetCount(attachments) < 1) return -2;
        CFMutableDictionaryRef dict = (CFMutableDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
        CFDictionarySetValue(dict, kCMSampleAttachmentKey_DisplayImmediately, kCFBooleanTrue);
        [renderer enqueueSampleBuffer:sample];
        [display submittedBuffer:image stamp:stamp];
        if (p.stream) return renderer_failed(renderer) ? -3 : 0;
        return renderer.status == AVQueuedSampleBufferRenderingStatusFailed ? -3 : 0;
    }} @catch (NSException *exception) { (void)exception; return -4; }
    @finally {
        // Exactly the references created above, even if enqueue/status throws.
        // A successful renderer enqueue retains its own sample reference.
        if (sample) CFRelease(sample);
        if (format) CFRelease(format);
    }
}
int32_t union_window_destroy(void *raw) {
    if (![NSThread isMainThread]) return -1;
    if (raw == liveButtonTraceOwner) liveButtonTraceOwner = NULL;
    @try { @autoreleasepool {
        UnionProbeWindow *p = CFBridgingRelease(raw);
        @try { return cleanup_window(p); }
        @finally {
            if (p && p->ownsButtonPostFilter) {
                p->ownsButtonPostFilter = NO;
                atomic_store(&viewerButtonPostFilter, false);
            }
            p = nil; // Consume the transferred owner on every exit.
        }
    }} @catch (NSException *exception) { (void)exception; return -2; }
}
