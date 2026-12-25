// Main-thread plain-text pasteboard. Compile with ARC,
// ARC exception cleanup and blocks. No exception or Objective-C object escapes.
#import <AppKit/NSPasteboard.h>
#import <AppKit/NSPasteboardItem.h>
#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <ImageIO/ImageIO.h>
#import <dispatch/dispatch.h>
#include <stdbool.h>
#include <stdint.h>

typedef NS_ENUM(unsigned, MissingText) {
    NoRetry,
    AwaitingTick,
    RetryReady,
};

// One viewer per process. The main thread lends the board exclusively to
// one read; no worker ever borrows a Rust pointer, callback or window.
@interface UnionRead : NSObject
@property NSInteger count;
@property (atomic) BOOL cancelled;
@property BOOL valid;
@property BOOL excluded;
@property NSData *data;
@property uint32_t width;
@property uint32_t height;
@end
@implementation UnionRead
@end

static dispatch_group_t reads;
static dispatch_group_t imageReads;

static bool idle(dispatch_group_t group) {
    return !group || dispatch_group_wait(group, DISPATCH_TIME_NOW) == 0;
}

bool union_clipboard_idle(void) {
    return idle(reads);
}

bool union_clipboard_image_idle(void) {
    return idle(imageReads);
}

@interface UnionClipboard : NSObject
@property NSPasteboard *board;
@property UnionRead *read;
@property NSTimer *timer;
@property NSInteger observed;
@property BOOL partialWrite;
@property BOOL image;
@property MissingText missing;
@property NSInteger missingCount;
@end
@implementation UnionClipboard
@end

// Catch inside each pool so exceptional operations still drain temporary
// objects. The outer guard also contains exceptions from the drain itself.
static void *startOwner(NSPasteboard *(^provide)(void), uint64_t *baseline, BOOL image) {
    @try {
        UnionClipboard *owner;
        @autoreleasepool { @try {
            dispatch_group_t group = image ? imageReads : reads;
            if (![NSThread isMainThread] || !idle(group)) return NULL;
            if (!group) {
                if (image) imageReads = dispatch_group_create();
                else reads = dispatch_group_create();
            }
            owner = [UnionClipboard new];
            owner.image = image;
            owner.board = provide();
            if (!owner.board) return NULL;
            owner.observed = owner.board.changeCount;
            *baseline = (uint64_t)owner.observed;
        } @catch (NSException *exception) { return NULL; } }
        return (__bridge_retained void *)owner;
    } @catch (NSException *exception) { return NULL; }
}

static void *startPasteboard(NSPasteboard *(^provide)(void), uint64_t *baseline) {
    return startOwner(provide, baseline, NO);
}

void *union_clipboard_image_start(uint64_t *baseline) {
    return startOwner(^{ return NSPasteboard.generalPasteboard; }, baseline, YES);
}

void *union_clipboard_start(uint64_t *baseline) {
    return startPasteboard(^{ return NSPasteboard.generalPasteboard; }, baseline);
}

void union_clipboard_stop(void *handle) {
    @try {
        @autoreleasepool { @try {
            UnionClipboard *owner = (__bridge_transfer UnionClipboard *)handle;
            // dataForType: cannot be interrupted. Abandon the self-contained
            // read; it has no callback, owner reference or publication path.
            // A new episode remains fenced by union_clipboard_idle().
            owner.read.cancelled = YES;
            [owner.timer invalidate];
        } @catch (NSException *exception) { return; } }
    } @catch (NSException *exception) { /* Timer also holds only a weak owner. */ }
}

bool union_clipboard_counter(void *handle, uint64_t *counter) {
    @try {
        @autoreleasepool { @try {
            UnionClipboard *owner = (__bridge UnionClipboard *)handle;
            // This count already differs from the policy's counter. It keeps
            // snapshot pending (and paste blocked) until the job is consumed.
            *counter = (uint64_t)(owner.read ? owner.read.count : owner.board.changeCount);
        } @catch (NSException *exception) { return false; } }
        return true;
    } @catch (NSException *exception) { return false; }
}

// NSPasteboard combines text from multiple items. Inspect the entire board,
// not just the item that advertised the first string.
static BOOL excludedTypes(NSArray<NSPasteboardType> *types) {
    return [types containsObject:NSPasteboardTypeFileURL] ||
           [types containsObject:@"com.apple.pasteboard.promised-file-url"] ||
           [types containsObject:@"org.nspasteboard.ConcealedType"] ||
           [types containsObject:@"org.nspasteboard.TransientType"] ||
           [types containsObject:@"de.petermaurer.TransientPasteboardType"];
}

static BOOL advertisesImage(NSArray<NSPasteboardType> *types) {
    return [types containsObject:NSPasteboardTypePNG] || [types containsObject:NSPasteboardTypeTIFF];
}

static void loadText(UnionRead *job, NSPasteboard *board, size_t limit) {
    @try {
        @autoreleasepool { @try {
            if (job.cancelled || board.changeCount != job.count) return;
            NSArray<NSPasteboardType> *types = board.types;
            // Images must not fall through to alternate text, even when DI/1 is off.
            job.excluded = excludedTypes(types) || advertisesImage(types);
            if (!job.excluded && [types containsObject:NSPasteboardTypeString]) {
                if (job.cancelled || board.changeCount != job.count) return;
                // May synchronously wait on a promised provider. Keep the
                // original UTF-8 bytes (including any leading U+FEFF).
                NSData *data = [board dataForType:NSPasteboardTypeString];
                if (job.cancelled) return;
                types = board.types;
                job.excluded = excludedTypes(types) || advertisesImage(types) ||
                    ![types containsObject:NSPasteboardTypeString] || data.length > limit;
                if (!job.excluded) job.data = [data copy];
            }
            job.valid = !job.cancelled && board.changeCount == job.count;
        } @catch (NSException *exception) { job.valid = NO; } }
    } @catch (NSException *exception) { job.valid = NO; }
}

static NSPasteboardType const remoteImage = @"dev.union.clipboard.remote-image";

static BOOL imageTypeExcluded(NSArray<NSPasteboardType> *types) {
    return excludedTypes(types) || [types containsObject:remoteImage];
}

static void loadImage(UnionRead *job, NSPasteboard *board, size_t limit,
                      uint32_t side, uint32_t pixels) {
    @try {
        @autoreleasepool { @try {
            if (job.cancelled || board.changeCount != job.count) return;
            NSArray<NSPasteboardItem *> *items = board.pasteboardItems;
            NSArray<NSPasteboardType> *types = board.types;
            job.excluded = items.count != 1 || imageTypeExcluded(types);
            NSPasteboardType type = [types containsObject:NSPasteboardTypePNG] ? NSPasteboardTypePNG :
                                   [types containsObject:NSPasteboardTypeTIFF] ? NSPasteboardTypeTIFF : nil;
            job.excluded |= type == nil;
            if (!job.excluded && type && !job.cancelled && board.changeCount == job.count) {
                NSData *data = [items.firstObject dataForType:type];
                if (job.cancelled || board.changeCount != job.count || imageTypeExcluded(board.types)) return;
                if (data.length && data.length <= limit) {
                    NSDictionary *options = @{(__bridge NSString *)kCGImageSourceShouldCache: @NO};
                    CGImageSourceRef source = CGImageSourceCreateWithData((__bridge CFDataRef)data,
                                                                          (__bridge CFDictionaryRef)options);
                    if (source) {
                        @try {
                            if (CGImageSourceGetType(source) &&
                                CFEqual(CGImageSourceGetType(source), (__bridge CFStringRef)type) &&
                                CGImageSourceGetCount(source) == 1 && CGImageSourceGetStatus(source) == kCGImageStatusComplete) {
                                NSDictionary *props = CFBridgingRelease(CGImageSourceCopyPropertiesAtIndex(source, 0, NULL));
                                uint64_t width = [props[(__bridge NSString *)kCGImagePropertyPixelWidth] unsignedLongLongValue];
                                uint64_t height = [props[(__bridge NSString *)kCGImagePropertyPixelHeight] unsignedLongLongValue];
                                if (width && height && width <= side && height <= side && width * height <= pixels && !job.cancelled) {
                                    CGImageRef image = CGImageSourceCreateImageAtIndex(source, 0, (__bridge CFDictionaryRef)options);
                                    if (image) {
                                        @try {
                                            if (CGImageGetWidth(image) == width && CGImageGetHeight(image) == height && !job.cancelled) {
                                                NSMutableData *rgba = [NSMutableData dataWithLength:width * height * 4];
                                                uint8_t *bytes = rgba.mutableBytes;
                                                CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
                                                CGContextRef context = (bytes && space) ? CGBitmapContextCreate(bytes, width, height, 8, width * 4, space,
                                                    kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast) : NULL;
                                                if (space) CGColorSpaceRelease(space);
                                                if (context) {
                                                    CGContextSetBlendMode(context, kCGBlendModeCopy);
                                                    CGContextDrawImage(context, CGRectMake(0, 0, width, height), image);
                                                    CGContextRelease(context);
                                                    if (!job.cancelled && board.changeCount == job.count) {
                                                        // CoreGraphics wrote premultiplied RGBA; PNG takes straight alpha.
                                                        for (size_t i = 0; i < width * height * 4; i += 4) {
                                                            unsigned a = bytes[i + 3];
                                                            if (a && a != 255) {
                                                                for (unsigned c = 0; c < 3; c++) {
                                                                    unsigned v = (bytes[i + c] * 255u + a / 2) / a;
                                                                    bytes[i + c] = v > 255 ? 255 : v;
                                                                }
                                                            }
                                                        }
                                                        job.width = (uint32_t)width;
                                                        job.height = (uint32_t)height;
                                                        job.data = rgba;
                                                    }
                                                }
                                            }
                                        } @finally { CGImageRelease(image); }
                                    }
                                }
                            }
                        } @finally { CFRelease(source); }
                    }
                }
            }
            job.valid = !job.cancelled && board.changeCount == job.count;
        } @catch (NSException *exception) { job.valid = NO; } }
    } @catch (NSException *exception) { job.valid = NO; }
}

static bool readPasteboard(void *handle, size_t limit, uint32_t side, uint32_t pixels,
                           uint64_t *counter, BOOL (^copy)(UnionRead *)) {
    @try {
        UnionClipboard *owner = (__bridge UnionClipboard *)handle;
        NSInteger before;
        BOOL partial;
        @autoreleasepool { @try {
            NSPasteboard *board = owner.board;
            UnionRead *job = owner.read;
            dispatch_group_t group = owner.image ? imageReads : reads;
            if (!idle(group)) return false;
            owner.read = nil;
            before = board.changeCount;
            if (job && (!job.valid || job.count != before)) return false;
            if (owner.missing == AwaitingTick && owner.missingCount == before) return false;
            partial = owner.partialWrite && before == owner.observed;
            if (!job && !partial) {
                job = [UnionRead new];
                job.count = before;
                owner.read = job;
                BOOL image = owner.image;
                dispatch_group_async(group, dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
                    if (image) loadImage(job, board, limit, side, pixels);
                    else loadText(job, board, limit);
                });
                return false;
            }
            BOOL excluded = partial || job.excluded;
            NSData *data = job.data;
            if (data && !copy(job)) return false;
            if (board.changeCount != before) return false;
            // Prepare may advance changeCount before the provider installs
            // text. Leave a new nil generation unobserved for one idle tick.
            if (!data && !excluded && before != owner.observed &&
                !(owner.missing == RetryReady && owner.missingCount == before)) {
                // The viewer already polls the counter. Only a delayed
                // provider needs a timer, never an idle or paused viewer.
                [owner.timer invalidate];
                __weak UnionClipboard *weakOwner = owner;
                NSTimer *timer = [NSTimer timerWithTimeInterval:0.5 repeats:NO block:^(NSTimer *tick) {
                    @try {
                        UnionClipboard *current = weakOwner;
                        if (current.timer == tick) current.missing = RetryReady;
                    } @catch (NSException *exception) { /* No exception across the run loop. */ }
                }];
                timer.tolerance = 0.1;
                [[NSRunLoop mainRunLoop] addTimer:timer forMode:NSDefaultRunLoopMode];
                owner.timer = timer;
                owner.missingCount = before;
                owner.missing = AwaitingTick;
                return false;
            }
        } @catch (NSException *exception) { return false; } }
        [owner.timer invalidate];
        owner.timer = nil;
        owner.missing = NoRetry;
        owner.observed = before;
        owner.partialWrite = partial;
        *counter = (uint64_t)before;
        return true;
    } @catch (NSException *exception) { return false; }
}

bool union_clipboard_read(void *handle, size_t limit, uint64_t *counter,
                          bool (*copy)(void *, const uint8_t *, size_t), void *output) {
    return readPasteboard(handle, limit, 0, 0, counter, ^BOOL(UnionRead *job) {
        return copy(output, job.data.bytes, job.data.length);
    });
}

bool union_clipboard_image_read(void *handle, size_t limit, uint32_t side, uint32_t pixels,
                                uint64_t *counter,
                                bool (*copy)(void *, uint32_t, uint32_t, const uint8_t *, size_t), void *output) {
    return readPasteboard(handle, limit, side, pixels, counter, ^BOOL(UnionRead *job) {
        return copy(output, job.width, job.height, job.data.bytes, job.data.length);
    });
}

bool union_clipboard_write(void *handle, uint64_t expected, const uint8_t *bytes,
                           size_t length, uint64_t *counter,
                           bool (*allowed)(const void *), const void *context) {
    @try {
        UnionClipboard *owner = (__bridge UnionClipboard *)handle;
        @autoreleasepool { @try {
            NSPasteboard *board = owner.board;
            if (owner.read || !idle(owner.image ? imageReads : reads)) return false;
            // Rust supplied valid bounded text or decoded, canonical PNG. Preflight the
            // entire item, including an owned copy, before claiming the board.
            NSData *data = [NSData dataWithBytes:bytes length:length];
            NSPasteboardItem *item = [NSPasteboardItem new];
            if (!data || ![item setData:data forType:owner.image ? NSPasteboardTypePNG : NSPasteboardTypeString]) return false;
            if (owner.image && ![item setData:[NSData data] forType:remoteImage]) return false;
            NSArray *items = @[item];

            // AppKit has no CAS. Even this last check cannot close the gap
            // before prepare; failure afterwards can leave an empty board.
            // Never roll back over a new owner, or export to Universal Clipboard.
            if ((uint64_t)board.changeCount != expected || !allowed(context)) return false;
            NSInteger claim = [board prepareForNewContentsWithOptions:NSPasteboardContentsCurrentHostOnly];
            if ((uint64_t)claim == expected) return false;
            owner.observed = claim;
            owner.missing = NoRetry;
            owner.partialWrite = YES;
            if (board.changeCount != claim || !allowed(context) || ![board writeObjects:items]) return false;
            NSInteger after = board.changeCount;
            if (after != claim || !allowed(context)) return false;
            *counter = (uint64_t)after;
        } @catch (NSException *exception) { return false; } }
        owner.partialWrite = NO;
        return true;
    } @catch (NSException *exception) { return false; }
}
