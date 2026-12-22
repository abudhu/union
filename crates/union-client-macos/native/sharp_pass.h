// One serial worker owns the pass. Only filter coefficients cross the CPU/GPU
// boundary; both decoder planes and the renderer's target stay on the GPU.
#import <CoreVideo/CoreVideo.h>
#import <Metal/Metal.h>
#include <math.h>

typedef struct { float position, weight; } SharpTap;
typedef struct { uint32_t offset, stride; } SharpAxis;

// The Keys-family cubic with Mitchell-Netravali B=-.24, C=.62. At 1:1
// its weights are [-.04, 1.08, -.04]; the shader limits excursions from
// the nonnegative reconstruction. Chroma uses a triangle, never sharpening.
static double sharp_weight(double t, BOOL chroma) {
    if (chroma) return fmax(0, 1 - t);
    if (t < 1) return 1.08 + t * t * (1.74 * t - 2.86);
    if (t < 2) return (2 - t) * (2 - t) * (.54 - .58 * t);
    return 0;
}

// The cubic crosses zero at ~0.93756. Through 15:8 reduction, each half
// of its positive lobe and each negative lobe spans <2 texels and fits
// in one linear fetch. Wider kernels need at most one extra pair beyond
// ceil(span / 2) because of the two sign changes.
static uint32_t sharp_stride(double step, BOOL chroma) {
    if (chroma) return (uint32_t)ceil(fmax(1, step));
    if (step <= 1) return 3;
    if (step <= 15.0 / 8) return 4;
    return (uint32_t)ceil(2 * step) + 1;
}

// Widen the kernel in source pixels when reducing. Pair adjacent coefficients
// of like sign into one hardware linear fetch.
static void sharp_axis(SharpTap *table, SharpAxis axis, NSUInteger count, double start,
                       double length, double phase, BOOL chroma) {
    double step = length / count, scale = fmax(1, step);
    double radius = (chroma ? 1 : 2) * scale;
    int span = (int)ceil(2 * radius);
    double lo = floor(start) + .5, hi = ceil(start + length) - .5;
    // Keep the two sides of a fractional stroke distinct for the range limiter.
    BOOL separateCenter = !chroma && axis.stride == 4;
    SharpTap *row = table + axis.offset;
    for (NSUInteger i = 0; i < count; ++i, row += axis.stride) {
        double center = start + (i + .5) * step + phase - .5;
        int first = (int)floor(center - radius) + 1;
        int split = separateCenter ? (int)floor(center) + 1 : first;
        double total = 0;
        unsigned n = 0;
        BOOL pending = NO;
        for (int j = first; j < first + span; ++j) {
            double w = sharp_weight(fabs(j - center) / scale, chroma);
            if (!w) continue;
            total += w;
            if (pending && j != split && (row[n - 1].weight > 0) == (w > 0)) {
                row[n - 1].weight += w;
                row[n - 1].position += w / row[n - 1].weight;
                pending = NO;
            } else {
                row[n++] = (SharpTap){j + .5, w};
                pending = YES;
            }
        }
        for (unsigned j = 0; j < n; ++j) {
            row[j].position = fmin(hi, fmax(lo, row[j].position));
            row[j].weight /= total;
        }
        // Padding must not contribute unrelated pixels to the shader's extrema.
        while (n < axis.stride) row[n++] = (SharpTap){row[0].position, 0};
    }
}

// H.264, HEVC and the host's DXGI YCbCr format default to left, vertically centered.
// A cosited sample is displaced by a quarter of a chroma texel.
static CGPoint sharp_chroma_phase(CVPixelBufferRef source) {
    id location = CFBridgingRelease(CVBufferCopyAttachment(source, kCVImageBufferChromaLocationTopFieldKey, NULL));
    if ([location isEqual:(__bridge id)kCVImageBufferChromaLocation_Center]) return CGPointZero;
    if ([location isEqual:(__bridge id)kCVImageBufferChromaLocation_TopLeft]) return CGPointMake(.25, .25);
    if ([location isEqual:(__bridge id)kCVImageBufferChromaLocation_Top]) return CGPointMake(0, .25);
    if ([location isEqual:(__bridge id)kCVImageBufferChromaLocation_BottomLeft]) return CGPointMake(.25, -.25);
    if ([location isEqual:(__bridge id)kCVImageBufferChromaLocation_Bottom]) return CGPointMake(0, -.25);
    return CGPointMake(.25, 0);
}

// Stringize MSL here so neither an external shader file nor the optional
// Metal compiler toolchain is needed at build time.
#define UNION_MSL(...) #__VA_ARGS__
static NSString *const sharp_source = @"#include <metal_stdlib>\n" UNION_MSL(
    using namespace metal;

    vertex float4 sharp_vertex(uint i [[vertex_id]]) {
        return float4(i == 1 ? 3.0f : -1.0f, i == 2 ? 3.0f : -1.0f, 0, 1);
    }

    fragment float4 sharp_fragment(float4 position [[position]],
                                   texture2d<float> luma [[texture(0)]],
                                   texture2d<float> chroma [[texture(1)]],
                                   device const float2 *taps [[buffer(0)]],
                                   constant uint2 *axes [[buffer(1)]]) {
        constexpr sampler linearPixel(coord::pixel, address::clamp_to_edge, filter::linear);
        uint2 p = uint2(position.xy);
        device const float2 *xs = taps + axes[0].x + p.x * axes[0].y;
        device const float2 *ys = taps + axes[1].x + p.y * axes[1].y;
        float filtered = 0, base = 0, norm = 0;
        float low = 1, high = 0;
        for (uint j = 0; j < axes[1].y; ++j) {
            float2 v = ys[j];
            for (uint i = 0; i < axes[0].y; ++i) {
                float2 u = xs[i];
                float value = luma.sample(linearPixel, float2(u.x, v.x)).r;
                low = min(low, value);
                high = max(high, value);
                float positive = max(0.0f, u.y) * max(0.0f, v.y);
                filtered += value * (u.y * v.y);
                base += value * positive;
                norm += positive;
            }
        }
        base /= norm;
        // Recover more cubic detail inside an edge, but allow very little
        // beyond the sampled luma envelope. Both budgets vanish on flat areas;
        // even at a high-contrast step ringing is limited to three Y codes.
        float span = high - low;
        float detail = 0.14f * span;
        float halo = min(0.04f * span, 3.0f / 255.0f);
        float enhanced = clamp(base + 1.4f * (filtered - base),
                               max(low - halo, base - detail), min(high + halo, base + detail));
        float y = (enhanced * 255 - 16) / 219;
        xs = taps + axes[2].x + p.x * axes[2].y;
        ys = taps + axes[3].x + p.y * axes[3].y;
        float2 uv = 0;
        for (uint j = 0; j < axes[3].y; ++j) {
            float2 v = ys[j];
            for (uint i = 0; i < axes[2].y; ++i) {
                float2 u = xs[i];
                uv += chroma.sample(linearPixel, float2(u.x, v.x)).rg * (u.y * v.y);
            }
        }
        uv = (uv * 255 - 128) / 224;
        return float4(y + float3(1.5748f * uv.y, -0.187324f * uv.x - 0.468124f * uv.y, 1.8556f * uv.x), 1);
    }
);
#undef UNION_MSL

@interface UnionSharpPass : NSObject {
    id<MTLCommandQueue> queue;
    id<MTLRenderPipelineState> pipeline;
    MTLRenderPassDescriptor *render;
    CVMetalTextureCacheRef cache;
    id<MTLBuffer> coefficients;
    SharpAxis axes[4]; // x, y for each plane
    CGRect aperture;
    CGSize outputSize;
    CGPoint chromaPhase;
}
- (instancetype)initWithDevice:(id<MTLDevice>)device;
- (int32_t)draw:(CVPixelBufferRef)source into:(id<MTLTexture>)target;
@end

@implementation UnionSharpPass
- (instancetype)initWithDevice:(id<MTLDevice>)device {
    self = [super init];
    if (!self) return nil;
    id<MTLLibrary> library = [device newLibraryWithSource:sharp_source options:nil error:NULL];
    MTLRenderPipelineDescriptor *desc = [MTLRenderPipelineDescriptor new];
    desc.vertexFunction = [library newFunctionWithName:@"sharp_vertex"];
    desc.fragmentFunction = [library newFunctionWithName:@"sharp_fragment"];
    if (!desc.vertexFunction || !desc.fragmentFunction) return nil;
    desc.colorAttachments[0].pixelFormat = MTLPixelFormatBGRA8Unorm;
    pipeline = [device newRenderPipelineStateWithDescriptor:desc error:NULL];
    queue = [device newCommandQueue];
    if (!pipeline || !queue) return nil;
    render = [MTLRenderPassDescriptor renderPassDescriptor];
    render.colorAttachments[0].loadAction = MTLLoadActionDontCare;
    render.colorAttachments[0].storeAction = MTLStoreActionStore;
    NSDictionary *attrs = @{(__bridge NSString *)kCVMetalTextureUsage:@(MTLTextureUsageShaderRead)};
    if (CVMetalTextureCacheCreate(NULL, NULL, device, (__bridge CFDictionaryRef)attrs, &cache)) return nil;
    return self;
}
- (void)dealloc {
    if (cache) CFRelease(cache);
}

// Build the polyphase tables only on geometry or chroma-siting changes. The
// preceding command has retired, so resizing never needs a second live set.
- (BOOL)prepare:(CGRect)clean size:(CGSize)size phase:(CGPoint)phase {
    if (CGRectEqualToRect(clean, aperture) && CGSizeEqualToSize(size, outputSize) &&
        CGPointEqualToPoint(phase, chromaPhase)) return YES;
    uint32_t count = 0;
    for (unsigned i = 0; i < 4; ++i) {
        double length = i & 1 ? clean.size.height : clean.size.width;
        NSUInteger pixels = i & 1 ? size.height : size.width;
        double step = length / pixels;
        axes[i] = (SharpAxis){count, i < 2 ? sharp_stride(step, NO) : sharp_stride(step / 2, YES)};
        count += pixels * axes[i].stride;
    }
    NSUInteger bytes = count * sizeof(SharpTap);
    if (coefficients.length < bytes) {
        coefficients = [queue.device newBufferWithLength:bytes options:MTLResourceStorageModeShared];
        if (!coefficients) { outputSize = CGSizeZero; return NO; }
    }
    SharpTap *table = coefficients.contents;
    sharp_axis(table, axes[0], size.width, clean.origin.x, clean.size.width, 0, NO);
    sharp_axis(table, axes[1], size.height, clean.origin.y, clean.size.height, 0, NO);
    sharp_axis(table, axes[2], size.width, clean.origin.x / 2, clean.size.width / 2, phase.x, YES);
    sharp_axis(table, axes[3], size.height, clean.origin.y / 2, clean.size.height / 2, phase.y, YES);
    aperture = clean;
    outputSize = size;
    chromaPhase = phase;
    return YES;
}

- (int32_t)draw:(CVPixelBufferRef)source into:(id<MTLTexture>)target {
    if (!source || CVPixelBufferGetPixelFormatType(source) != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
        target.pixelFormat != MTLPixelFormatBGRA8Unorm || target.device != queue.device) return -3;
    CGRect clean = CVImageBufferGetCleanRect(source);
    // Core Video reports a lower-left origin; Metal pixel centers start at top left.
    size_t width = CVPixelBufferGetWidthOfPlane(source, 0), height = CVPixelBufferGetHeightOfPlane(source, 0);
    if (!(clean.size.width > 0 && clean.size.height > 0 && clean.origin.x >= 0 && clean.origin.y >= 0 &&
          CGRectGetMaxX(clean) <= width && CGRectGetMaxY(clean) <= height)) return -3;
    clean.origin.y = height - CGRectGetMaxY(clean);
    if (![self prepare:clean size:CGSizeMake(target.width, target.height) phase:sharp_chroma_phase(source)]) return -3;
    CVMetalTextureRef y = NULL, uv = NULL;
    @try {
        if (CVMetalTextureCacheCreateTextureFromImage(NULL, cache, source, NULL, MTLPixelFormatR8Unorm,
                                                      width, height, 0, &y) ||
            CVMetalTextureCacheCreateTextureFromImage(NULL, cache, source, NULL, MTLPixelFormatRG8Unorm,
                CVPixelBufferGetWidthOfPlane(source, 1), CVPixelBufferGetHeightOfPlane(source, 1), 1, &uv)) return -3;
        id<MTLTexture> luma = CVMetalTextureGetTexture(y), chroma = CVMetalTextureGetTexture(uv);
        if (!luma || !chroma) return -3;
        render.colorAttachments[0].texture = target;
        id<MTLCommandBuffer> command = [queue commandBuffer];
        id<MTLRenderCommandEncoder> encoder = [command renderCommandEncoderWithDescriptor:render];
        if (!encoder) return -3;
        [encoder setRenderPipelineState:pipeline];
        [encoder setFragmentTexture:luma atIndex:0];
        [encoder setFragmentTexture:chroma atIndex:1];
        [encoder setFragmentBuffer:coefficients offset:0 atIndex:0];
        [encoder setFragmentBytes:axes length:sizeof(axes) atIndex:1];
        [encoder drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
        [encoder endEncoding];
        [command commit];
        [command waitUntilCompleted];
        return command.status == MTLCommandBufferStatusCompleted ? 0 : -3;
    } @finally {
        // Metal's own texture references don't protect the underlying decoder
        // slot. Keep both Core Video wrappers through GPU completion as well.
        if (y) CFRelease(y);
        if (uv) CFRelease(uv);
        render.colorAttachments[0].texture = nil;
    }
}
@end
