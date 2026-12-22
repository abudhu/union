#import <QuartzCore/CAMetalLayer.h>
#include "sharp_pass.h"
#include <os/lock.h>

// Opaque copy of Rust's PictureStamp. Both renderers return the stamp of
// the visible buffer, never that of a newer submission to the same layer.
typedef struct { uint64_t number, receivedNS; uint8_t mode; } PictureStamp;

// One mailbox per surface. Metal may complete out of order or after the
// surface has been replaced. A handler owns only this mailbox, not the
// window, a drawable, an input grant or a pointer into Rust.
@interface UnionPresented : NSObject {
@public
    os_unfair_lock lock;
    PictureStamp latest;
    BOOL retired;
}
@end
@implementation UnionPresented
- (instancetype)init {
    if ((self = [super init])) lock = OS_UNFAIR_LOCK_INIT;
    return self;
}
@end

// The main thread owns layer geometry and presentation. A single job may
// acquire a drawable (nextDrawable can block for a second) and write its
// texture, but cannot present it or touch the window. Only a new, authorized
// enqueue turn can present the finished drawing for this exact source/layer.
@interface UnionSharpQueue : NSObject {
    CAMetalLayer *_surface;
    dispatch_group_t work;
    BOOL preparing;
    id<MTLDevice> device;
    UnionSharpPass *pass;
    CVPixelBufferRef pending;
    CAMetalLayer *destination;
    id<CAMetalDrawable> finished;
    int32_t status;
    UnionPresented *presented;
    dispatch_group_t callbacks;
}
@property(nonatomic, readonly) CAMetalLayer *surface;
- (void)prepare;
- (BOOL)attach:(CALayer *)parent layout:(DisplayLayout)layout;
- (void)detach;
- (int32_t)poll:(CVPixelBufferRef)image stamp:(PictureStamp)stamp;
- (PictureStamp)observation;
- (BOOL)discardUntil:(dispatch_time_t)deadline;
@end

@implementation UnionSharpQueue
- (instancetype)init {
    if ((self = [super init])) {
        work = dispatch_group_create();
        callbacks = dispatch_group_create();
    }
    return self;
}
- (void)dealloc { CVPixelBufferRelease(pending); }
// Compile outside the admission turn. A cold compiler can cost much more
// than a frame; Fit and Pixel Perfect never wait for pipeline creation.
- (void)prepare {
    device = MTLCreateSystemDefaultDevice();
    if (!device) return;
    preparing = YES;
    dispatch_group_async(work, dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        @try { @autoreleasepool {
            self->pass = [[UnionSharpPass alloc] initWithDevice:self->device];
        }} @catch (NSException *exception) { (void)exception; self->pass = nil; }
    });
}
- (void)detach {
    if (presented) {
        os_unfair_lock_lock(&presented->lock);
        presented->retired = YES;
        os_unfair_lock_unlock(&presented->lock);
        presented = nil;
    }
    [_surface removeFromSuperlayer];
    _surface = nil;
}
- (BOOL)attach:(CALayer *)parent layout:(DisplayLayout)d {
    // New swap chain on resize or reentry. Never resize a texture out from
    // under the worker or allow a prior mode's raster to arm the new layout.
    if (_surface && (_surface.superlayer != parent ||
        !CGSizeEqualToSize(_surface.drawableSize, d.image.size))) [self detach];
    if (!_surface) {
        if (!device) return NO;
        _surface = [CAMetalLayer layer];
        if (!_surface) return NO;
        _surface.actions = @{ @"position":NSNull.null, @"bounds":NSNull.null,
                              @"zPosition":NSNull.null,
                              @"contentsScale":NSNull.null, @"drawableSize":NSNull.null };
        _surface.device = device;
        _surface.pixelFormat = MTLPixelFormatBGRA8Unorm;
        _surface.framebufferOnly = YES;
        _surface.maximumDrawableCount = 3;
        CGColorSpaceRef color = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        if (!color) return NO;
        @try { _surface.colorspace = color; } @finally { CGColorSpaceRelease(color); }
        [parent addSublayer:_surface];
    }
    _surface.contentsScale = d.scale;
    _surface.frame = d.frame;
    if (!CGSizeEqualToSize(_surface.drawableSize, d.image.size)) _surface.drawableSize = d.image.size;
    return _surface.superlayer == parent && NSEqualRects(_surface.frame, d.frame);
}
- (PictureStamp)observation {
    if (!presented) return (PictureStamp){0};
    os_unfair_lock_lock(&presented->lock);
    PictureStamp stamp = presented->latest;
    os_unfair_lock_unlock(&presented->lock);
    return stamp;
}
- (void)clear {
    CVPixelBufferRelease(pending);
    pending = NULL;
    destination = nil;
    finished = nil;
}
- (BOOL)discardUntil:(dispatch_time_t)deadline {
    if (dispatch_group_wait(callbacks, deadline)) return NO;
    if (!pending && !preparing) return YES;
    if (dispatch_group_wait(work, deadline)) return NO;
    preparing = NO;
    if (pending) [self clear];
    return YES;
}
- (int32_t)poll:(CVPixelBufferRef)image stamp:(PictureStamp)stamp {
    if (!_surface || dispatch_group_wait(work, DISPATCH_TIME_NOW)) return 1;
    preparing = NO;
    if (!pass) return -3;
    if (pending) {
        if (pending == image && destination == _surface) {
            @try {
                if (status) return status;
                if (!presented) presented = [UnionPresented new];
                UnionPresented *mail = presented;
                if (!mail || !stamp.number) return -3;
                dispatch_group_t active = callbacks;
                [finished addPresentedHandler:^(id<MTLDrawable> drawable) {
                    os_unfair_lock_lock(&mail->lock);
                    BOOL enter = !mail->retired;
                    if (enter) dispatch_group_enter(active);
                    os_unfair_lock_unlock(&mail->lock);
                    if (!enter) return;
                    @try {
                        if (drawable.presentedTime > 0) {
                            os_unfair_lock_lock(&mail->lock);
                            if (!mail->retired && stamp.number > mail->latest.number) mail->latest = stamp;
                            os_unfair_lock_unlock(&mail->lock);
                        }
                    } @catch (NSException *e) { (void)e; }
                    @finally { dispatch_group_leave(active); }
                }];
                [finished present];
                return 0;
            } @finally { [self clear]; }
        }
        [self clear];
    }
    pending = CVPixelBufferRetain(image);
    destination = _surface;
    dispatch_group_async(work, dispatch_get_global_queue(QOS_CLASS_USER_INTERACTIVE, 0), ^{
        @try { @autoreleasepool {
            // Exhausted drawable pool: report backpressure, never a frame
            // or a fatal GPU error. Only a later authorized turn may retry.
            self->finished = [self->destination nextDrawable];
            self->status = self->finished ?
                [self->pass draw:self->pending into:self->finished.texture] : 3;
        }} @catch (NSException *exception) { (void)exception; self->status = -4; }
    });
    return 2;
}
@end
