// Standalone, app-local fault tests. Never creates NSApplication or an NSWindow.
// Include the shipping implementation, but instrument real CoreMedia creates and
// releases only in this test translation unit. No runtime/environment fault seam.
#import <AppKit/AppKit.h>
#import <AVFoundation/AVFoundation.h>
#import <QuartzCore/QuartzCore.h>
#import <VideoToolbox/VideoToolbox.h>
#include <stdio.h>
#include <stdlib.h>

static CMVideoFormatDescriptionRef tracked_format;
static CMSampleBufferRef tracked_sample;
static unsigned format_creates, format_releases, sample_creates, sample_releases;
static unsigned pixel_final_releases, failures;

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
    CFRelease(object);
}
#define CMVideoFormatDescriptionCreateForImageBuffer tracked_format_create
#define CMSampleBufferCreateReadyWithImageBuffer tracked_sample_create
#define CFRelease tracked_release
#include "../native/probe.m"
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
static unsigned owner_deallocs, layer_deallocs, window_deallocs, renderer_deallocs;
static unsigned destroy_faults;
enum { FlushFault = 1, DetachFault = 2, OrderOutFault = 4, CloseFault = 8 };

// NSObject doubles expose the exact SDK signatures without constructing renderers,
// layers or UI windows. The actual CMSampleBuffer/CVPixelBuffer remain native.
@interface UnionTestRenderer : NSObject
@property BOOL throwEnqueue;
@property BOOL throwStatus;
@property BOOL ready;
- (BOOL)isReadyForMoreMediaData;
- (AVQueuedSampleBufferRenderingStatus)status;
- (void)enqueueSampleBuffer:(CMSampleBufferRef)sample;
- (void)flush;
@end
@implementation UnionTestRenderer
- (BOOL)isReadyForMoreMediaData { return self.ready; }
- (AVQueuedSampleBufferRenderingStatus)status {
    if (self.throwStatus) fault();
    return AVQueuedSampleBufferRenderingStatusRendering;
}
- (void)enqueueSampleBuffer:(CMSampleBufferRef)sample {
    ++enqueue_calls;
    check(sample && CFGetTypeID(sample) == CMSampleBufferGetTypeID(), "enqueue received real CMSampleBuffer");
    check(CMSampleBufferGetImageBuffer(sample) != NULL, "sample owns a real pixel buffer");
    if (self.throwEnqueue) fault();
}
- (void)flush { ++flush_calls; if (destroy_faults & FlushFault) fault(); }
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

@interface UnionTestOwner : UnionProbeWindow
@end
@implementation UnionTestOwner
- (void)dealloc { ++owner_deallocs; }
@end

static void test_enqueue(BOOL throw_enqueue, BOOL throw_status, BOOL ready) {
    tracked_format = NULL; tracked_sample = NULL;
    format_creates = format_releases = sample_creates = sample_releases = 0;
    pixel_final_releases = enqueue_calls = 0;
    int32_t result;
    @autoreleasepool {
        UnionProbeWindow *owner = [UnionProbeWindow new];
        UnionTestLayer *layer = [UnionTestLayer new];
        UnionTestRenderer *renderer = [UnionTestRenderer new];
        renderer.throwEnqueue = throw_enqueue; renderer.throwStatus = throw_status; renderer.ready = ready;
        layer.renderer = renderer; owner.layer = (id)layer;
        void *bytes = calloc(16 * 16, 4);
        check(bytes != NULL, "allocate owned synthetic pixels");
        CVPixelBufferRef image = NULL;
        CVReturn status = CVPixelBufferCreateWithBytes(kCFAllocatorDefault, 16, 16,
            kCVPixelFormatType_32BGRA, bytes, 16 * 4, release_pixels, NULL, NULL, &image);
        check(status == kCVReturnSuccess && image != NULL, "create real CVPixelBuffer");
        if (!image) { free(bytes); return; }
        result = union_window_enqueue((__bridge void *)owner, image, 0, 30);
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

int main(void) {
    @autoreleasepool {
        check([NSThread isMainThread], "test runs on main thread");
        test_enqueue(YES, NO, YES);
        test_enqueue(NO, YES, YES);
        test_enqueue(NO, NO, YES);
        test_enqueue(NO, NO, NO);
        test_destroy(0);
        test_destroy(FlushFault);
        test_destroy(DetachFault);
        test_destroy(OrderOutFault);
        test_destroy(CloseFault);
        test_destroy(FlushFault | DetachFault | OrderOutFault | CloseFault);
    }
    printf("{\"native_exception_cases\":10,\"failures\":%u,\"ui_windows_created\":0}\n", failures);
    return failures ? EXIT_FAILURE : EXIT_SUCCESS;
}
