// Compile the general-pasteboard entry too, but never call it. The only
// replacement is the board provider in this standalone test translation unit.
#define union_clipboard_start unused_general_start
#import "../../native/clipboard.m"
#undef union_clipboard_start
#include <assert.h>

static __weak UnionClipboard *live;

// Only the synchronous test driver waits. Production polls readiness.
void await_sample(void) {
    assert(!dispatch_group_wait(reads, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC)));
}

#ifdef DISPOSABLE_PASTEBOARD
static NSPasteboard *unique;
static NSPasteboard *provide(void) {
    assert(!unique);
    unique = [NSPasteboard pasteboardWithUniqueName];
    return unique;
}
void finish(void) {
    @try {
        @autoreleasepool { [unique releaseGlobally]; unique = nil; }
    } @catch (NSException *exception) { abort(); }
}
#else
// No NSPasteboard instance or NSApplication. Only local value objects and
// a timer fired synchronously; injected changes occur inside AppKit calls.
static unsigned drained;
static dispatch_semaphore_t entered, resume;
void block_read(void) {
    entered = dispatch_semaphore_create(0);
    resume = dispatch_semaphore_create(0);
}
void await_read(void) {
    assert(!dispatch_semaphore_wait(entered, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC)));
}
void resume_read(void) { dispatch_semaphore_signal(resume); }
@interface DrainWitness : NSObject
@end
@implementation DrainWitness
- (void)dealloc { ++drained; }
@end

static void throwWithDeferredObject(void) {
    __autoreleasing DrainWitness *token = [DrainWitness new];
    (void)token;
    @throw [NSException exceptionWithName:@"ClipboardFault" reason:nil userInfo:nil];
}

@interface FakeBoard : NSObject
@property NSInteger count;
@property NSData *text;
@property NSPasteboardType marker;
@property unsigned reads, prepares, writes, fault;
@end
@implementation FakeBoard
- (NSInteger)changeCount { return _count; }
- (NSArray<NSPasteboardType> *)types {
    return _marker ? @[NSPasteboardTypeString, _marker] : @[NSPasteboardTypeString];
}
- (NSData *)dataForType:(NSPasteboardType)type {
    assert([type isEqual:NSPasteboardTypeString]);
    ++_reads;
    assert(![NSThread isMainThread]);
    if (_fault == 9) {
        dispatch_semaphore_signal(entered);
        assert(!dispatch_semaphore_wait(resume, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC)));
    }
    if (_fault == 1) ++_count;
    if (_fault == 2) throwWithDeferredObject();
    if (_fault == 7) _marker = @"org.nspasteboard.ConcealedType";
    return _text;
}
- (NSInteger)prepareForNewContentsWithOptions:(NSPasteboardContentsOptions)options {
    assert(options == NSPasteboardContentsCurrentHostOnly);
    ++_prepares;
    _text = nil;
    NSInteger claimed = (_count += 7);
    if (_fault == 3) { ++_count; _text = [@"other" dataUsingEncoding:NSUTF8StringEncoding]; }
    return claimed;
}
- (BOOL)writeObjects:(NSArray<NSPasteboardItem *> *)objects {
    ++_writes;
    assert(objects.count == 1 && [objects.firstObject.types isEqual:@[NSPasteboardTypeString]]);
    _text = [objects.firstObject dataForType:NSPasteboardTypeString];
    if (_fault == 4) { ++_count; _text = [@"other" dataUsingEncoding:NSUTF8StringEncoding]; }
    if (_fault == 5) throwWithDeferredObject();
    return _fault != 6;
}
@end

static FakeBoard *board;
static NSTimer *pending;
void remember_retry(void) {
    @autoreleasepool {
        pending = live.timer;
        assert(pending.valid);
    }
}
void check_stopped(void) {
    @autoreleasepool {
        assert(!live && !pending.valid);
        pending = nil;
    }
}
static NSPasteboard *provide(void) {
    assert([NSThread isMainThread]);
    if (!board) {
        board = [FakeBoard new];
        board.count = 0x100000007;
        board.text = [@"old" dataUsingEncoding:NSUTF8StringEncoding];
    }
    return (NSPasteboard *)board;
}
void check_state(unsigned reads, unsigned prepares, unsigned writes) {
    assert(board.reads == reads && board.prepares == prepares && board.writes == writes);
    if (reads >= 9) assert(drained == (writes >= 6 ? 2u : 1u));
}
void tick(void) {
    @try {
        @autoreleasepool {
            NSTimer *timer = live.timer;
            assert(timer.valid);
            [timer fire];
            assert(!timer.valid);
        }
    } @catch (NSException *exception) { abort(); }
}
void finish_copy(void) {
    @try {
        @autoreleasepool { board.text = [@"delayed" dataUsingEncoding:NSUTF8StringEncoding]; }
    } @catch (NSException *exception) { abort(); }
}
void change(unsigned fault) { board.fault = fault; board.count++; }
void invalid_text(unsigned kind) {
    @try {
        @autoreleasepool {
            change(kind == 8 ? 7 : 0);
            board.marker = nil;
            if (kind == 0) board.text = nil;
            if (kind >= 4) {
                board.text = [@"plain fallback" dataUsingEncoding:NSUTF8StringEncoding];
                if (kind == 4) board.marker = @"public.file-url";
                if (kind == 5) board.marker = @"org.nspasteboard.ConcealedType";
                if (kind == 6) board.marker = @"org.nspasteboard.TransientType";
                if (kind == 7) board.marker = @"de.petermaurer.TransientPasteboardType";
            }
            if (kind == 1) board.text = [NSData dataWithBytes:"a\0b" length:3];
            if (kind == 2) board.text = [NSData dataWithBytes:"\xed\xa0\x80" length:3];
            if (kind == 3) {
                NSString *longText = [@"" stringByPaddingToLength:20000 withString:@"界" startingAtIndex:0];
                board.text = [longText dataUsingEncoding:NSUTF8StringEncoding];
            }
        }
    } @catch (NSException *exception) { abort(); }
}
#endif

void *union_clipboard_start(uint64_t *baseline) {
    void *handle = startPasteboard(^{ return provide(); }, baseline);
    if (handle) live = (__bridge UnionClipboard *)handle;
    return handle;
}
