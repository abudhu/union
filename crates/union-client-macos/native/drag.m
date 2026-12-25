// D2 native file-promise source. The caller must retain it through the drag
// and all promise requests, and cancel it when the admission is retired.
#import <AppKit/AppKit.h>
#include <copyfile.h>
#include <errno.h>
#include <stdio.h>
#include <sys/stat.h>
#include <sys/mount.h>

// A drag destination only uses NSDraggingInfo.draggingPasteboard. Never
// reinterpret a missing board or a general pasteboard as a drag selection.
static NSArray<NSURL *> *dragSelection(NSPasteboard *board, NSDragOperation offered) {
    if (!(offered & NSDragOperationCopy) || !board || [board.name isEqualToString:NSPasteboardNameGeneral]) return nil;
    @try {
        NSInteger stamp = board.changeCount;
        NSArray<NSPasteboardItem *> *items = board.pasteboardItems;
        if (!items.count || items.count > 1024) return nil;
        NSMutableArray<NSURL *> *selection = [NSMutableArray arrayWithCapacity:items.count];
        for (NSPasteboardItem *item in items) {
            NSString *value = [item stringForType:NSPasteboardTypeFileURL];
            NSURL *url = value ? [NSURL URLWithString:value] : nil;
            if (!url.isFileURL || (url.host.length && ![url.host isEqualToString:@"localhost"]) ||
                ![url.path hasPrefix:@"/"]) return nil;
            [selection addObject:url];
        }
        return board.changeCount == stamp ? selection : nil;
    } @catch (NSException *exception) { return nil; }
}

@interface UnionDragSource : NSObject <NSDraggingSource, NSFilePromiseProviderDelegate>
@property(nonatomic, readonly) NSArray<NSFilePromiseProvider *> *items;
- (instancetype)initWithStagedRoots:(NSArray<NSURL *> *)roots;
- (NSDragOperation)operationForContext:(NSDraggingContext)context;
// The guard runs on the promise queue under the publication lock. It must
// only sample local state, never block, call AppKit or retain this source.
- (BOOL)authorizeDropWhile:(BOOL (^)(void))live;
- (void)cancel;
@end

@implementation UnionDragSource {
    NSOperationQueue *_queue;
    NSArray<NSURL *> *_roots;
    NSMutableIndexSet *_remaining;
    BOOL (^_live)(void);
    BOOL _cancelled;
}
- (instancetype)initWithStagedRoots:(NSArray<NSURL *> *)roots {
    if (!(self = [super init]) || !roots.count || roots.count > 1024) return nil;
    _queue = [NSOperationQueue new];
    _queue.maxConcurrentOperationCount = 1;
    NSMutableArray *items = [NSMutableArray arrayWithCapacity:roots.count];
    for (NSURL *root in roots) {
        struct stat st;
        if (!root.isFileURL || !root.lastPathComponent.length || lstat(root.fileSystemRepresentation, &st) ||
            !(S_ISDIR(st.st_mode) || S_ISREG(st.st_mode))) return nil;
        NSFilePromiseProvider *item = [[NSFilePromiseProvider alloc]
            initWithFileType:S_ISDIR(st.st_mode) ? @"public.directory" : @"public.data" delegate:self];
        item.userInfo = root;
        [items addObject:item];
    }
    _roots = [roots copy];
    _items = [items copy];
    return self;
}
// One source per gesture. Advertising Copy and staging roots do not authorize
// a write. Only the owner of the accepted drop may release the promises.
- (BOOL)authorizeDropWhile:(BOOL (^)(void))live {
    @synchronized (self) {
        if (_cancelled || _remaining || !live) return NO;
        _live = [live copy];
        _remaining = [NSMutableIndexSet indexSetWithIndexesInRange:NSMakeRange(0, _items.count)];
        return YES;
    }
}
// Caller holds the same lock as cancel. Once the original admission is
// gone, a later session cannot revive unclaimed items from this drag.
- (BOOL)mayPublishLocked {
    if (!_cancelled && !_live()) _cancelled = YES;
    return !_cancelled;
}
- (NSURL *)claimRoot:(NSFilePromiseProvider *)item {
    NSUInteger index = [_items indexOfObjectIdenticalTo:item];
    @synchronized (self) {
        if (index == NSNotFound || ![_remaining containsIndex:index] || ![self mayPublishLocked]) return nil;
        [_remaining removeIndex:index];
        return _roots[index];
    }
}
- (void)cancel { @synchronized (self) { _cancelled = YES; } }
- (BOOL)cancelled { @synchronized (self) { return _cancelled; } }
- (NSDragOperation)operationForContext:(NSDraggingContext)context {
    return context == NSDraggingContextOutsideApplication && ![self cancelled] ? NSDragOperationCopy : NSDragOperationNone;
}
- (NSDragOperation)draggingSession:(NSDraggingSession *)session sourceOperationMaskForDraggingContext:(NSDraggingContext)context {
    (void)session;
    return [self operationForContext:context];
}
- (BOOL)ignoreModifierKeysForDraggingSession:(NSDraggingSession *)session { (void)session; return YES; }
- (NSString *)filePromiseProvider:(NSFilePromiseProvider *)item fileNameForType:(NSString *)type {
    (void)type;
    return [(NSURL *)item.userInfo lastPathComponent].precomposedStringWithCanonicalMapping;
}
- (NSOperationQueue *)operationQueueForFilePromiseProvider:(NSFilePromiseProvider *)item {
    (void)item;
    return _queue;
}

static int copyStatus(int what, int stage, copyfile_state_t state, const char *src, const char *dst, void *ctx) {
    (void)what; (void)stage; (void)state; (void)dst;
    UnionDragSource *source = (__bridge UnionDragSource *)ctx;
    struct stat st;
    return [source cancelled] || !src || lstat(src, &st) || !(S_ISDIR(st.st_mode) || S_ISREG(st.st_mode))
        ? COPYFILE_QUIT : COPYFILE_CONTINUE;
}

- (NSError *)copyRoot:(NSURL *)root toURL:(NSURL *)url {
    if ([self cancelled]) return [NSError errorWithDomain:NSPOSIXErrorDomain code:ECANCELED userInfo:nil];
    if (!url.isFileURL || !url.lastPathComponent.length)
        return [NSError errorWithDomain:NSPOSIXErrorDomain code:EINVAL userInfo:nil];
    // Finder selects the exact destination. Copy to a private sibling first;
    // a failed copy, cancellation or collision cannot publish partial bytes.
    NSURL *parent = url.URLByDeletingLastPathComponent;
    struct statfs volume;
    if ((url.host.length && ![url.host isEqualToString:@"localhost"]) ||
        statfs(parent.fileSystemRepresentation, &volume) || !(volume.f_flags & MNT_LOCAL)) {
        return [NSError errorWithDomain:NSPOSIXErrorDomain code:EINVAL userInfo:nil];
    }
    NSURL *slate = [parent URLByAppendingPathComponent:@".union-copy.XXXXXXXX" isDirectory:YES];
    char *scratch = strdup(slate.fileSystemRepresentation);
    if (!scratch) return [NSError errorWithDomain:NSPOSIXErrorDomain code:ENOMEM userInfo:nil];
    if (!mkdtemp(scratch)) {
        int error = errno;
        free(scratch);
        return [NSError errorWithDomain:NSPOSIXErrorDomain code:error userInfo:nil];
    }
    NSURL *directory = [NSURL fileURLWithFileSystemRepresentation:scratch isDirectory:YES relativeToURL:nil];
    free(scratch);
    NSURL *partial = [directory URLByAppendingPathComponent:@"item" isDirectory:NO];
    int error = EIO;
    copyfile_state_t state = copyfile_state_alloc();
    if (state) {
        uint32_t forbid = 1;
        if (!copyfile_state_set(state, COPYFILE_STATE_STATUS_CB, copyStatus) &&
            !copyfile_state_set(state, COPYFILE_STATE_STATUS_CTX, (__bridge void *)self) &&
            !copyfile_state_set(state, COPYFILE_STATE_FORBID_CROSS_MOUNT, &forbid)) {
            if (copyfile(root.fileSystemRepresentation, partial.fileSystemRepresentation, state,
                         COPYFILE_DATA | COPYFILE_RECURSIVE | COPYFILE_EXCL | COPYFILE_NOFOLLOW)) {
                error = errno;
            } else {
                @synchronized (self) {
                    error = ![self mayPublishLocked] ? ECANCELED :
                        renamex_np(partial.fileSystemRepresentation, url.fileSystemRepresentation, RENAME_EXCL) ? errno : 0;
                }
            }
        }
        copyfile_state_free(state);
    }
    [NSFileManager.defaultManager removeItemAtURL:directory error:NULL];
    return error ? [NSError errorWithDomain:NSPOSIXErrorDomain code:error userInfo:nil] : nil;
}
- (void)filePromiseProvider:(NSFilePromiseProvider *)item writePromiseToURL:(NSURL *)url completionHandler:(void (^)(NSError *))complete {
    NSError *error;
    @try {
        NSURL *root = [self claimRoot:item];
        error = root ? [self copyRoot:root toURL:url]
                     : [NSError errorWithDomain:NSPOSIXErrorDomain code:ECANCELED userInfo:nil];
    } @catch (NSException *exception) {
        (void)exception;
        error = [NSError errorWithDomain:NSPOSIXErrorDomain code:EIO userInfo:nil];
    }
    complete(error);
}
@end
