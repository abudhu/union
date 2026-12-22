// Main-thread plain-text pasteboard. Compile with ARC,
// ARC exception cleanup and blocks. No exception or Objective-C object escapes.
#import <AppKit/NSPasteboard.h>
#import <AppKit/NSPasteboardItem.h>
#import <Foundation/Foundation.h>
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
@end
@implementation UnionRead
@end

static dispatch_group_t reads;

bool union_clipboard_idle(void) {
    return !reads || dispatch_group_wait(reads, DISPATCH_TIME_NOW) == 0;
}

@interface UnionClipboard : NSObject
@property NSPasteboard *board;
@property UnionRead *read;
@property NSTimer *timer;
@property NSInteger observed;
@property BOOL partialWrite;
@property MissingText missing;
@property NSInteger missingCount;
@end
@implementation UnionClipboard
@end

// Catch inside each pool so exceptional operations still drain temporary
// objects. The outer guard also contains exceptions from the drain itself.
static void *startPasteboard(NSPasteboard *(^provide)(void), uint64_t *baseline) {
    @try {
        UnionClipboard *owner;
        @autoreleasepool { @try {
            if (![NSThread isMainThread] || !union_clipboard_idle()) return NULL;
            if (!reads) reads = dispatch_group_create();
            owner = [UnionClipboard new];
            owner.board = provide();
            if (!owner.board) return NULL;
            owner.observed = owner.board.changeCount;
            *baseline = (uint64_t)owner.observed;
        } @catch (NSException *exception) { return NULL; } }
        return (__bridge_retained void *)owner;
    } @catch (NSException *exception) { return NULL; }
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
           [types containsObject:@"org.nspasteboard.ConcealedType"] ||
           [types containsObject:@"org.nspasteboard.TransientType"] ||
           [types containsObject:@"de.petermaurer.TransientPasteboardType"];
}

static void loadText(UnionRead *job, NSPasteboard *board, size_t limit) {
    @try {
        @autoreleasepool { @try {
            if (job.cancelled || board.changeCount != job.count) return;
            NSArray<NSPasteboardType> *types = board.types;
            job.excluded = excludedTypes(types);
            if (!job.excluded && [types containsObject:NSPasteboardTypeString]) {
                if (job.cancelled || board.changeCount != job.count) return;
                // May synchronously wait on a promised provider. Keep the
                // original UTF-8 bytes (including any leading U+FEFF).
                NSData *data = [board dataForType:NSPasteboardTypeString];
                if (job.cancelled) return;
                types = board.types;
                job.excluded = excludedTypes(types) ||
                    ![types containsObject:NSPasteboardTypeString] || data.length > limit;
                if (!job.excluded) job.data = [data copy];
            }
            job.valid = !job.cancelled && board.changeCount == job.count;
        } @catch (NSException *exception) { job.valid = NO; } }
    } @catch (NSException *exception) { job.valid = NO; }
}

bool union_clipboard_read(void *handle, size_t limit, uint64_t *counter,
                          bool (*copy)(void *, const uint8_t *, size_t), void *output) {
    @try {
        UnionClipboard *owner = (__bridge UnionClipboard *)handle;
        NSInteger before;
        BOOL partial;
        @autoreleasepool { @try {
            NSPasteboard *board = owner.board;
            UnionRead *job = owner.read;
            if (!union_clipboard_idle()) return false;
            owner.read = nil;
            before = board.changeCount;
            if (job && (!job.valid || job.count != before)) return false;
            if (owner.missing == AwaitingTick && owner.missingCount == before) return false;
            partial = owner.partialWrite && before == owner.observed;
            if (!job && !partial) {
                job = [UnionRead new];
                job.count = before;
                owner.read = job;
                dispatch_group_async(reads, dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
                    loadText(job, board, limit);
                });
                return false;
            }
            BOOL excluded = partial || job.excluded;
            NSData *data = job.data;
            if (data && !copy(output, data.bytes, data.length)) return false;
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

bool union_clipboard_write(void *handle, uint64_t expected, const uint8_t *bytes,
                           size_t length, uint64_t *counter,
                           bool (*allowed)(const void *), const void *context) {
    @try {
        UnionClipboard *owner = (__bridge UnionClipboard *)handle;
        @autoreleasepool { @try {
            NSPasteboard *board = owner.board;
            if (owner.read || !union_clipboard_idle()) return false;
            // Rust supplied valid, bounded, NUL-free UTF-8. Preflight the
            // entire item, including an owned copy, before claiming the board.
            NSData *data = [NSData dataWithBytes:bytes length:length];
            NSPasteboardItem *item = [NSPasteboardItem new];
            if (!data || ![item setData:data forType:NSPasteboardTypeString]) return false;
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
