// Invoked only by the ignored offline decoder test. stdout is binary: raw
// parameter sets, then two length-prefixed samples per codec, each framed by u32be.
#import <Foundation/Foundation.h>
#import <VideoToolbox/VideoToolbox.h>
#include <stdio.h>
#include <stdlib.h>

static void check(OSStatus status, const char *operation) {
    if (status != noErr) {
        fprintf(stderr, "%s: %d\n", operation, (int)status);
        exit(EXIT_FAILURE);
    }
}
#define OK(call) check((call), #call)
#define REQUIRE(condition) check((condition) ? noErr : -1, #condition)

static void record(const void *bytes, size_t length) {
    REQUIRE(bytes && length && length <= UINT32_MAX);
    uint32_t size = CFSwapInt32HostToBig((uint32_t)length);
    REQUIRE(fwrite(&size, sizeof(size), 1, stdout) == 1);
    REQUIRE(fwrite(bytes, 1, length, stdout) == length);
}

static void parameter_sets(CMFormatDescriptionRef format, bool hevc) {
    size_t count = hevc ? 3 : 2;
    for (size_t i = 0; i < count; ++i) {
        const uint8_t *nal = NULL;
        size_t length = 0;
        int prefix = 0;
        if (hevc) {
            OK(CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(format, i, &nal, &length, NULL, &prefix));
        } else {
            OK(CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, i, &nal, &length, NULL, &prefix));
        }
        REQUIRE(prefix == 4);
        record(nal, length);
    }
}

static void fill(CVPixelBufferRef image, bool main10, int frame) {
    REQUIRE(CVPixelBufferGetWidth(image) == BENCH_WIDTH && CVPixelBufferGetHeight(image) == BENCH_HEIGHT);
    REQUIRE(CVPixelBufferGetPlaneCount(image) == 2);
    OK(CVPixelBufferLockBaseAddress(image, 0));
    for (size_t plane = 0; plane < 2; ++plane) {
        uint8_t *base = CVPixelBufferGetBaseAddressOfPlane(image, plane);
        size_t stride = CVPixelBufferGetBytesPerRowOfPlane(image, plane);
        REQUIRE(base && stride >= BENCH_WIDTH * (main10 ? 2u : 1u));
        for (size_t y = 0; y < CVPixelBufferGetHeightOfPlane(image, plane); ++y) {
            uint8_t *row = base + y * stride;
            for (size_t x = 0; x < BENCH_WIDTH; ++x) {
                unsigned quadrant = (x >= BENCH_WIDTH / 2) + 2 * (y >= BENCH_HEIGHT / 2);
                unsigned value = plane ? 128 : 48 * (frame ? 4 - quadrant : 1 + quadrant);
                if (main10) ((uint16_t *)row)[x] = (value * 4 + (plane ? 0 : 1)) << 6;
                else row[x] = value;
            }
        }
    }
    OK(CVPixelBufferUnlockBaseAddress(image, 0));
}

static void encode(CMVideoCodecType codec, CFStringRef profile, bool main10) {
    NSDictionary *spec = @{ (__bridge NSString *)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: @YES };
    OSType pixel = main10 ? kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
                          : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    NSDictionary *source = @{ (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey: @(pixel),
                              (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{} };
    VTCompressionSessionRef session = NULL;
    OK(VTCompressionSessionCreate(NULL, BENCH_WIDTH, BENCH_HEIGHT, codec, (__bridge CFDictionaryRef)spec,
                                  (__bridge CFDictionaryRef)source, NULL, NULL, NULL, &session));
    NSDictionary *properties = @{
        (__bridge NSString *)kVTCompressionPropertyKey_ProfileLevel: (__bridge NSString *)profile,
        (__bridge NSString *)kVTCompressionPropertyKey_AllowFrameReordering: @NO,
        (__bridge NSString *)kVTCompressionPropertyKey_RealTime: @YES,
        (__bridge NSString *)kVTCompressionPropertyKey_ExpectedFrameRate: @(BENCH_FPS),
        (__bridge NSString *)kVTCompressionPropertyKey_AverageBitRate: @16000000,
        (__bridge NSString *)kVTCompressionPropertyKey_ColorPrimaries: (__bridge NSString *)kCVImageBufferColorPrimaries_ITU_R_709_2,
        (__bridge NSString *)kVTCompressionPropertyKey_TransferFunction: (__bridge NSString *)kCVImageBufferTransferFunction_ITU_R_709_2,
        (__bridge NSString *)kVTCompressionPropertyKey_YCbCrMatrix: (__bridge NSString *)kCVImageBufferYCbCrMatrix_ITU_R_709_2,
    };
    OK(VTSessionSetProperties(session, (__bridge CFDictionaryRef)properties));
    OK(VTCompressionSessionPrepareToEncodeFrames(session));
    CFTypeRef hardware = NULL;
    OK(VTSessionCopyProperty(session, kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder, NULL, &hardware));
    REQUIRE(hardware == kCFBooleanTrue);
    CFRelease(hardware);
    CVPixelBufferPoolRef pool = VTCompressionSessionGetPixelBufferPool(session);
    REQUIRE(pool);
    for (int frame = 0; frame < 2; ++frame) {
        CVPixelBufferRef image = NULL;
        OK(CVPixelBufferPoolCreatePixelBuffer(NULL, pool, &image));
        REQUIRE(CVPixelBufferGetPixelFormatType(image) == pixel);
        fill(image, main10, frame);
        __block CMSampleBufferRef sample = NULL;
        VTCompressionOutputHandler callback = ^(OSStatus status, VTEncodeInfoFlags flags, CMSampleBufferRef buffer) {
            OK(status);
            REQUIRE(!(flags & kVTEncodeInfo_FrameDropped) && buffer && !sample);
            sample = (CMSampleBufferRef)CFRetain(buffer);
        };
        CMTime pts = CMTimeMake(frame, BENCH_FPS);
        OK(VTCompressionSessionEncodeFrameWithOutputHandler(session, image, pts, CMTimeMake(1, BENCH_FPS),
                                                           NULL, NULL, callback));
        CVPixelBufferRelease(image);
        OK(VTCompressionSessionCompleteFrames(session, kCMTimeInvalid));
        REQUIRE(sample && CMSampleBufferGetNumSamples(sample) == 1);
        REQUIRE(CMTimeCompare(CMSampleBufferGetPresentationTimeStamp(sample), pts) == 0);
        if (!frame) parameter_sets(CMSampleBufferGetFormatDescription(sample), codec == kCMVideoCodecType_HEVC);
        CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
        REQUIRE(block);
        size_t length = CMBlockBufferGetDataLength(block);
        NSMutableData *data = [NSMutableData dataWithLength:length];
        OK(CMBlockBufferCopyDataBytes(block, 0, length, data.mutableBytes));
        record(data.bytes, length);
        CFRelease(sample);
    }
    VTCompressionSessionInvalidate(session);
    CFRelease(session);
}

int main(void) {
    @autoreleasepool {
        encode(kCMVideoCodecType_H264, kVTProfileLevel_H264_Baseline_AutoLevel, false);
        encode(kCMVideoCodecType_HEVC, kVTProfileLevel_HEVC_Main_AutoLevel, false);
        encode(kCMVideoCodecType_HEVC, kVTProfileLevel_HEVC_Main10_AutoLevel, true);
    }
    return fflush(stdout) == 0 ? EXIT_SUCCESS : EXIT_FAILURE;
}
