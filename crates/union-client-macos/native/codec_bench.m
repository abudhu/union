// Offline comparison only. No application, display, streaming decoder or renderer.
#import <Foundation/Foundation.h>
#import <VideoToolbox/VideoToolbox.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

typedef struct {
    char *text;
    size_t capacity;
} BenchError;

static bool fail(BenchError error, const char *format, ...) __attribute__((format(printf, 2, 3)));
static bool fail(BenchError error, const char *format, ...) {
    va_list args;
    va_start(args, format);
    vsnprintf(error.text, error.capacity, format, args);
    va_end(args);
    return false;
}

typedef struct {
    CMVideoFormatDescriptionRef format;
    VTDecompressionSessionRef session;
    size_t width, height, next;
    int32_t fps;
    bool main10;
} BenchDecoder;

bool union_bench_destroy(BenchDecoder *decoder, BenchError error) {
    OSStatus status = noErr;
    @try { @autoreleasepool {
        @try {
            if (decoder->session) {
                @try {
                    // Also finishes delayed frames. Invalidate even if draining fails.
                    status = VTDecompressionSessionWaitForAsynchronousFrames(decoder->session);
                } @finally {
                    VTDecompressionSessionInvalidate(decoder->session);
                }
            }
        } @finally {
            if (decoder->session) CFRelease(decoder->session);
            if (decoder->format) CFRelease(decoder->format);
        }
    }} @catch (...) {
        return fail(error, "exception tearing down VideoToolbox decoder");
    } @finally {
        free(decoder);
    }
    return status == noErr || fail(error, "VideoToolbox drain failed: %d", (int)status);
}

static bool configure(BenchDecoder *decoder, size_t count, const uint8_t *const *sets,
                      const size_t *sizes, BenchError error) {
    OSStatus status = count == 2
        ? CMVideoFormatDescriptionCreateFromH264ParameterSets(NULL, count, sets, sizes, 4, &decoder->format)
        : CMVideoFormatDescriptionCreateFromHEVCParameterSets(NULL, count, sets, sizes, 4, NULL, &decoder->format);
    if (status != noErr) return fail(error, "invalid video parameter sets: %d", (int)status);
    CGSize size = CMVideoFormatDescriptionGetPresentationDimensions(decoder->format, false, true);
    if (size.width != decoder->width || size.height != decoder->height)
        return fail(error, "parameter set dimensions %.0fx%.0f, expected %zux%zu",
                    size.width, size.height, decoder->width, decoder->height);
    CFTypeRef depth = CMFormatDescriptionGetExtension(decoder->format, kCMFormatDescriptionExtension_BitsPerComponent);
    if (depth && !CFEqual(depth, (__bridge CFNumberRef)@(decoder->main10 ? 10 : 8)))
        return fail(error, "source bit depth mismatch: expected %d bits", decoder->main10 ? 10 : 8);
    if (CMFormatDescriptionGetExtension(decoder->format, kCMFormatDescriptionExtension_FullRangeVideo) == kCFBooleanTrue)
        return fail(error, "expected video range, not full range");

    NSDictionary *spec = @{ (__bridge NSString *)kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder: @YES };
    // The parser verified the emitted SPS depth independently. Require an
    // SDK-defined CPU-readable layout; VT may otherwise return packed 'p420'.
    OSType layout = decoder->main10 ? kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
                                    : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    NSDictionary *attrs = @{ (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey: @(layout) };
    status = VTDecompressionSessionCreate(NULL, decoder->format, (__bridge CFDictionaryRef)spec,
                                          (__bridge CFDictionaryRef)attrs, NULL, &decoder->session);
    if (status != noErr) return fail(error, "hardware VideoToolbox decoder unavailable: %d", (int)status);
    status = VTSessionSetProperty(decoder->session, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
    if (status != noErr) return fail(error, "VideoToolbox real-time mode unavailable: %d", (int)status);
    CFTypeRef hardware = NULL;
    @try {
        status = VTSessionCopyProperty(decoder->session, kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
                                       NULL, &hardware);
        if (status != noErr || hardware != kCFBooleanTrue)
            return fail(error, "VideoToolbox hardware decode not confirmed: %d", (int)status);
    } @finally {
        if (hardware) CFRelease(hardware);
    }
    return true;
}

BenchDecoder *union_bench_create(size_t count, const uint8_t *const *sets, const size_t *sizes,
                                 bool main10, size_t width, size_t height, int32_t fps, BenchError error) {
    BenchDecoder *decoder = calloc(1, sizeof(*decoder));
    if (!decoder) {
        fail(error, "decoder allocation failed");
        return NULL;
    }
    decoder->width = width;
    decoder->height = height;
    decoder->fps = fps;
    decoder->main10 = main10;
    @try { @autoreleasepool {
        if (configure(decoder, count, sets, sizes, error)) return decoder;
    }} @catch (...) {
        fail(error, "exception configuring VideoToolbox decoder");
    }
    union_bench_destroy(decoder, error);
    return NULL;
}

static bool extract(const BenchDecoder *decoder, CVPixelBufferRef image, uint16_t *luma, BenchError error) {
    if (!image || CFGetTypeID(image) != CVPixelBufferGetTypeID())
        return fail(error, "VideoToolbox returned no pixel buffer");
    OSType actual = CVPixelBufferGetPixelFormatType(image);
    OSType expected = decoder->main10 ? kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
                                      : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    if (actual != expected)
        return fail(error, "native pixel format/depth mismatch: got 0x%08x, expected %s",
                    (unsigned)actual, decoder->main10 ? "x420 (10-bit)" : "420v (8-bit)");
    size_t width = CVPixelBufferGetWidth(image), height = CVPixelBufferGetHeight(image);
    CGRect clean = CVImageBufferGetCleanRect(image);
    if (width != decoder->width || height != decoder->height || clean.size.width != width ||
        clean.size.height != height || CVPixelBufferGetPlaneCount(image) != 2 ||
        CVPixelBufferGetWidthOfPlane(image, 0) != width || CVPixelBufferGetHeightOfPlane(image, 0) != height)
        return fail(error, "invalid decoded dimensions/planes: %zux%zu, expected %zux%zu",
                    width, height, decoder->width, decoder->height);

    CVReturn status = CVPixelBufferLockBaseAddress(image, kCVPixelBufferLock_ReadOnly);
    if (status != kCVReturnSuccess) return fail(error, "locking decoded luma failed: %d", (int)status);
    @try {
        const uint8_t *base = CVPixelBufferGetBaseAddressOfPlane(image, 0);
        size_t stride = CVPixelBufferGetBytesPerRowOfPlane(image, 0);
        if (!base || stride < width * (decoder->main10 ? 2 : 1))
            return fail(error, "invalid decoded luma address or stride");
        for (size_t y = 0; y < height; ++y) {
            const uint8_t *row = base + y * stride;
            if (decoder->main10) {
                const uint16_t *words = (const uint16_t *)row;
                for (size_t x = 0; x < width; ++x) luma[x] = words[x] >> 6;
            } else {
                for (size_t x = 0; x < width; ++x) luma[x] = (uint16_t)row[x] << 2;
            }
            luma += width;
        }
    } @finally {
        status = CVPixelBufferUnlockBaseAddress(image, kCVPixelBufferLock_ReadOnly);
    }
    return status == kCVReturnSuccess || fail(error, "unlocking decoded luma failed: %d", (int)status);
}

static bool submit(BenchDecoder *decoder, CMSampleBufferRef sample, CMTime pts,
                   uint16_t *luma, uint64_t *elapsed, BenchError error) {
    __block size_t count = 0;
    __block uint64_t end = 0;
    __block OSStatus result = noErr;
    __block VTDecodeInfoFlags flags = 0;
    __block CMTime returned = kCMTimeInvalid;
    __block id image = nil;
    __block bool exception = false;
    VTDecompressionOutputHandler output = ^(OSStatus status, VTDecodeInfoFlags info,
                                            CVImageBufferRef buffer, CMTime time, CMTime duration) {
        end = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
        (void)duration;
        ++count;
        result = status;
        flags = info;
        returned = time;
        // Retain the borrowed image, never capture a Rust slice in the block.
        @try { image = (__bridge id)buffer; } @catch (...) { exception = true; }
    };
    VTDecodeInfoFlags submitted = 0;
    // Both async and temporal processing are off: the SDK guarantees callback
    // completion before return. Timing stops on entry, not after CPU readback.
    uint64_t start = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    OSStatus status = VTDecompressionSessionDecodeFrameWithOutputHandler(decoder->session, sample, 0,
                                                                        &submitted, output);
    if (status != noErr) return fail(error, "VideoToolbox submission failed: %d", (int)status);
    if (exception) return fail(error, "exception retaining decoded image");
    if (count != 1) return fail(error, "expected one VideoToolbox callback, got %zu", count);
    if (result != noErr) return fail(error, "VideoToolbox callback failed: %d", (int)result);
    flags |= submitted;
    if (flags & (kVTDecodeInfo_FrameDropped | kVTDecodeInfo_SkippedLeadingFrameDropped | kVTDecodeInfo_FrameInterrupted))
        return fail(error, "VideoToolbox dropped or interrupted frame (flags 0x%x)", (unsigned)flags);
    if (!CMTIME_IS_NUMERIC(returned) || CMTimeCompare(returned, pts) != 0)
        return fail(error, "out-of-order VideoToolbox callback for frame %zu", decoder->next);
    *elapsed = (end - start) / 1000;
    return extract(decoder, (__bridge CVPixelBufferRef)image, luma, error);
}

bool union_bench_decode(BenchDecoder *decoder, size_t frame, const uint8_t *bytes, size_t length,
                        uint16_t *luma, uint64_t *elapsed, BenchError error) {
    if (frame != decoder->next)
        return fail(error, "out-of-order decoder input: got frame %zu, expected %zu", frame, decoder->next);
    @try { @autoreleasepool {
        CMBlockBufferRef block = NULL;
        CMSampleBufferRef sample = NULL;
        @try {
            // CoreMedia may retain compressed bytes independently of the submit call.
            OSStatus status = CMBlockBufferCreateWithMemoryBlock(NULL, NULL, length, NULL, NULL,
                                                                 0, length, 0, &block);
            if (status == noErr) status = CMBlockBufferReplaceDataBytes(bytes, block, 0, length);
            if (status != noErr) return fail(error, "creating compressed block failed: %d", (int)status);
            CMSampleTimingInfo timing = { CMTimeMake(1, decoder->fps), CMTimeMake((int64_t)frame, decoder->fps),
                                          kCMTimeInvalid };
            status = CMSampleBufferCreateReady(NULL, block, decoder->format, 1, 1, &timing, 1, &length, &sample);
            if (status != noErr) return fail(error, "creating compressed sample failed: %d", (int)status);
            if (!submit(decoder, sample, timing.presentationTimeStamp, luma, elapsed, error)) return false;
            ++decoder->next;
            return true;
        } @finally {
            if (sample) CFRelease(sample);
            if (block) CFRelease(block);
        }
    }} @catch (...) {
        return fail(error, "exception decoding frame %zu", frame);
    }
}
