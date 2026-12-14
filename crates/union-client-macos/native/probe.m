// All Objective-C selectors are compiler-checked against the installed SDK.
// Provisional offline bridge; replace with objc2 once dependencies are authorized.
#import <AppKit/AppKit.h>
#import <AVFoundation/AVFoundation.h>
#import <QuartzCore/QuartzCore.h>
#import <VideoToolbox/VideoToolbox.h>
#include <stdlib.h>

typedef void (*UnionOutput)(void *, int32_t, uint32_t, void *, int64_t, int32_t);
typedef struct {
    VTDecompressionSessionRef session;
    CMVideoFormatDescriptionRef format;
    UnionOutput output;
    void *context;
} UnionDecoder;

static void output_callback(void *context, void *source, OSStatus status,
                            VTDecodeInfoFlags flags, CVImageBufferRef image,
                            CMTime pts, CMTime duration) {
    (void)source; (void)duration;
    UnionDecoder *d = context;
    // Borrowed image: Rust must retain before this callback returns.
    d->output(d->context, status, flags, image, pts.value, pts.timescale);
}
void *union_decoder_create(const uint8_t *sps, size_t sps_len,
                           const uint8_t *pps, size_t pps_len,
                           UnionOutput output, void *context,
                           int32_t *status_out, int32_t *hardware_out) {
    *status_out = -1; *hardware_out = 0;
    if (!sps || !pps || !output || !context || sps_len < 4 || pps_len < 2 || sps_len > 4096 || pps_len > 4096) return NULL;
    UnionDecoder *d = calloc(1, sizeof(*d));
    if (!d) return NULL;
    d->output = output; d->context = context;
    const uint8_t *sets[] = { sps, pps };
    const size_t sizes[] = { sps_len, pps_len };
    OSStatus status = CMVideoFormatDescriptionCreateFromH264ParameterSets(kCFAllocatorDefault, 2, sets, sizes, 4, &d->format);
    if (status != noErr) goto failed;
    @autoreleasepool {
        NSDictionary *spec = @{ (__bridge NSString *)kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder: @YES };
        NSDictionary *attrs = @{ (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
                                 (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{} };
        VTDecompressionOutputCallbackRecord cb = { output_callback, d };
        status = VTDecompressionSessionCreate(kCFAllocatorDefault, d->format, (__bridge CFDictionaryRef)spec, (__bridge CFDictionaryRef)attrs, &cb, &d->session);
    }
    if (status != noErr) goto failed;
    CFTypeRef using_hw = NULL;
    status = VTSessionCopyProperty(d->session, kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder, kCFAllocatorDefault, &using_hw);
    if (status == noErr && using_hw && CFGetTypeID(using_hw) == CFBooleanGetTypeID()) *hardware_out = CFBooleanGetValue(using_hw);
    if (using_hw) CFRelease(using_hw);
    if (status != noErr || !*hardware_out) { if (status == noErr) status = -12906; goto failed; }
    *status_out = noErr;
    return d;
failed:
    if (d->session) { VTDecompressionSessionInvalidate(d->session); CFRelease(d->session); }
    if (d->format) CFRelease(d->format);
    free(d); *status_out = status;
    return NULL;
}
int32_t union_decoder_submit(void *raw, const uint8_t *bytes, size_t length, int64_t index) {
    UnionDecoder *d = raw;
    if (!d || !bytes || length == 0 || length > 4 * 1024 * 1024) return -1;
    CMBlockBufferRef block = NULL;
    CMSampleBufferRef sample = NULL;
    OSStatus status = CMBlockBufferCreateWithMemoryBlock(kCFAllocatorDefault, NULL, length, kCFAllocatorDefault, NULL, 0, length, 0, &block);
    if (status != noErr) goto done;
    // Copy: input Vec lifetime is never borrowed by an asynchronous decoder.
    status = CMBlockBufferReplaceDataBytes(bytes, block, 0, length);
    if (status != noErr) goto done;
    CMSampleTimingInfo timing = { CMTimeMake(1, 30), CMTimeMake(index, 30), kCMTimeInvalid };
    status = CMSampleBufferCreateReady(kCFAllocatorDefault, block, d->format, 1, 1, &timing, 1, &length, &sample);
    if (status != noErr) goto done;
    status = VTDecompressionSessionDecodeFrame(d->session, sample, kVTDecodeFrame_EnableAsynchronousDecompression, NULL, NULL);
done:
    if (sample) CFRelease(sample);
    if (block) CFRelease(block);
    return status;
}
int32_t union_decoder_wait(void *raw) {
    UnionDecoder *d = raw;
    return VTDecompressionSessionWaitForAsynchronousFrames(d->session);
}
int32_t union_decoder_destroy(void *raw) {
    UnionDecoder *d = raw;
    // Context is still live. Drain even on the error/early-exit RAII path.
    OSStatus status = VTDecompressionSessionWaitForAsynchronousFrames(d->session);
    VTDecompressionSessionInvalidate(d->session);
    CFRelease(d->session); CFRelease(d->format); free(d);
    return status;
}
void union_image_retain(void *image) { CVPixelBufferRetain(image); }
void union_image_release(void *image) { CVPixelBufferRelease(image); }

@interface UnionProbeWindow : NSObject
@property(strong) NSWindow *window;
@property(strong) AVSampleBufferDisplayLayer *layer;
@end
@implementation UnionProbeWindow
@end

// Every owned-window teardown action is independent: a renderer exception must
// not prevent detachment or closing. Keep the first failure sticky.
static int32_t cleanup_window(UnionProbeWindow *p) {
    int32_t result = 0;
    @try { [p.layer.sampleBufferRenderer flush]; }
    @catch (NSException *exception) { (void)exception; result = -2; }
    @try { [p.layer removeFromSuperlayer]; }
    @catch (NSException *exception) { (void)exception; result = -2; }
    @try { [p.window orderOut:nil]; }
    @catch (NSException *exception) { (void)exception; result = -2; }
    @try { [p.window close]; }
    @catch (NSException *exception) { (void)exception; result = -2; }
    return result;
}

void *union_window_create(void) {
    if (![NSThread isMainThread]) return NULL;
    UnionProbeWindow *p = nil;
    @try { @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        [NSApp finishLaunching];
        NSScreen *screen = [NSScreen mainScreen];
        if (!screen) return NULL;
        NSRect visible = [screen visibleFrame];
        NSRect rect = NSMakeRect(NSMinX(visible), NSMinY(visible) + visible.size.height * 0.2,
                                 visible.size.width * 0.5, visible.size.height * 0.6);
        p = [UnionProbeWindow new];
        p.window = [[NSWindow alloc] initWithContentRect:rect
            styleMask:(NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskResizable)
            backing:NSBackingStoreBuffered defer:NO];
        [p.window setReleasedWhenClosed:NO];
        p.window.title = @"Union — LOCAL_MAC_SYNTHETIC native decode probe";
        NSView *view = p.window.contentView;
        view.wantsLayer = YES;
        p.layer = [AVSampleBufferDisplayLayer new];
        p.layer.frame = view.bounds;
        p.layer.autoresizingMask = kCALayerWidthSizable | kCALayerHeightSizable;
        p.layer.videoGravity = AVLayerVideoGravityResizeAspect;
        [view.layer addSublayer:p.layer];
        [p.window makeKeyAndOrderFront:nil];
        [p.window orderFrontRegardless];
        [CATransaction flush];
        return (void *)CFBridgingRetain(p);
    }} @catch (NSException *exception) {
        (void)exception;
        cleanup_window(p); // Also close a partially constructed/ordered window.
        return NULL;
    }
}
int32_t union_window_poll(void *raw, int32_t *displayed_image) {
    if (![NSThread isMainThread]) return -1;
    *displayed_image = 0;
    @try { @autoreleasepool {
        UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
        // Ordinary app-local event loop. No event taps/global input hooks.
        for (unsigned i = 0; i < 32; ++i) {
            NSEvent *event = [NSApp nextEventMatchingMask:NSEventMaskAny untilDate:[NSDate distantPast]
                inMode:NSDefaultRunLoopMode dequeue:YES];
            if (!event) break;
            [NSApp sendEvent:event];
        }
        [NSApp updateWindows];
        [CATransaction flush];
        if (!p.window.visible) return -2;
        AVSampleBufferVideoRenderer *renderer = p.layer.sampleBufferRenderer;
        if (renderer.status == AVQueuedSampleBufferRenderingStatusFailed || renderer.requiresFlushToResumeDecoding) return -3;
        CVPixelBufferRef image = [renderer copyDisplayedPixelBuffer];
        if (image) { *displayed_image = 1; CVPixelBufferRelease(image); }
        return (int32_t)renderer.status;
    }} @catch (NSException *exception) { (void)exception; return -4; }
}
int32_t union_window_enqueue(void *raw, void *image, int64_t value, int32_t scale) {
    if (![NSThread isMainThread] || !image || scale <= 0) return -1;
    CMVideoFormatDescriptionRef format = NULL;
    CMSampleBufferRef sample = NULL;
    @try { @autoreleasepool {
        UnionProbeWindow *p = (__bridge UnionProbeWindow *)raw;
        AVSampleBufferVideoRenderer *renderer = p.layer.sampleBufferRenderer;
        if (!renderer.readyForMoreMediaData) return 1;
        OSStatus status = CMVideoFormatDescriptionCreateForImageBuffer(kCFAllocatorDefault, image, &format);
        if (status != noErr) return status;
        CMSampleTimingInfo timing = { CMTimeMake(1, 30), CMTimeMake(value, scale), kCMTimeInvalid };
        status = CMSampleBufferCreateReadyWithImageBuffer(kCFAllocatorDefault, image, format, &timing, &sample);
        if (status != noErr) return status;
        CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, true);
        if (!attachments || CFArrayGetCount(attachments) < 1) return -2;
        CFMutableDictionaryRef dict = (CFMutableDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
        CFDictionarySetValue(dict, kCMSampleAttachmentKey_DisplayImmediately, kCFBooleanTrue);
        [renderer enqueueSampleBuffer:sample];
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
    @try { @autoreleasepool {
        UnionProbeWindow *p = CFBridgingRelease(raw);
        @try { return cleanup_window(p); }
        @finally { p = nil; } // Consume the transferred owner on every exit.
    }} @catch (NSException *exception) { (void)exception; return -2; }
}
