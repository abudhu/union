// Standalone operator opt-in, not compiled into Union.app.
#import "../../native/drag.m"
#include <assert.h>
#include <limits.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>

static NSString *const FileName = @"Union-Drag-File.txt";
static NSString *const DirName = @"Union-Drag-Folder";
static NSString *const Nested = @"inside.txt";
static NSString *const FileText = @"Union local drag gate: file\n";
static NSString *const DirText = @"Union local drag gate: directory\n";
static const NSTimeInterval Budget = 120;

static void finish(int code, const char *report) {
    fprintf(code ? stderr : stdout, "%s\n", report);
    exit(code);
}

static BOOL verify(NSURL *folder) {
    NSURL *file = [folder URLByAppendingPathComponent:FileName];
    NSURL *nested = [[folder URLByAppendingPathComponent:DirName] URLByAppendingPathComponent:Nested];
    return [[NSString stringWithContentsOfURL:file encoding:NSUTF8StringEncoding error:NULL] isEqualToString:FileText] &&
        [[NSString stringWithContentsOfURL:nested encoding:NSUTF8StringEncoding error:NULL] isEqualToString:DirText];
}

static BOOL empty(NSURL *folder) {
    NSArray<NSURL *> *items = [NSFileManager.defaultManager contentsOfDirectoryAtURL:folder
                                                        includingPropertiesForKeys:nil options:0 error:NULL];
    // Finder may leave its view settings in this disposable folder.
    return items && (items.count == 0 || (items.count == 1 && [items.firstObject.lastPathComponent isEqualToString:@".DS_Store"]));
}

// Normalize only the two macOS system spellings of a local path. Never resolve
// a dragged URL through arbitrary links or open a file chosen by the peer.
static NSString *fixturePath(NSURL *url) {
    if (!url.isFileURL || (url.host.length && ![url.host isEqualToString:@"localhost"]) ||
        ![url.path hasPrefix:@"/"]) return nil;
    NSString *path = url.path;
    if ([path hasPrefix:@"/var/"] || [path hasPrefix:@"/tmp/"])
        path = [@"/private" stringByAppendingString:path];
    return path.precomposedStringWithCanonicalMapping;
}

static BOOL exactFixtureURL(NSURL *url, NSURL *expected) {
    NSString *path = fixturePath(url);
    return path && [path isEqualToString:fixturePath(expected)];
}

// Resolve only paths constructed inside the probe's private fixture. Compare
// back to the known spelling to reject replaced ancestor directories as well
// as replaced leaf links.
static NSURL *canonicalLocalDirectory(NSURL *directory) {
    char path[PATH_MAX];
    struct statfs volume;
    if (!directory || !realpath(directory.fileSystemRepresentation, path) ||
        statfs(path, &volume) || !(volume.f_flags & MNT_LOCAL)) return nil;
    return [NSURL fileURLWithFileSystemRepresentation:path isDirectory:YES relativeToURL:nil];
}

static BOOL fixtureNode(NSURL *url, mode_t type) {
    struct stat st;
    struct statfs volume;
    char path[PATH_MAX];
    if (!fixturePath(url) || lstat(url.fileSystemRepresentation, &st) ||
        (st.st_mode & S_IFMT) != type || !realpath(url.fileSystemRepresentation, path) ||
        statfs(path, &volume) || !(volume.f_flags & MNT_LOCAL)) return NO;
    NSURL *resolved = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:type == S_IFDIR relativeToURL:nil];
    return exactFixtureURL(url, resolved);
}

static BOOL fixtureRoots(NSArray<NSURL *> *expected) {
    return expected.count == 2 && fixtureNode(expected[0], S_IFREG) && fixtureNode(expected[1], S_IFDIR);
}

static BOOL matchesFixture(NSArray<NSURL *> *offered, NSArray<NSURL *> *expected) {
    if (offered.count != 2 || !fixtureRoots(expected)) return NO;
    return (exactFixtureURL(offered[0], expected[0]) && exactFixtureURL(offered[1], expected[1])) ||
        (exactFixtureURL(offered[0], expected[1]) && exactFixtureURL(offered[1], expected[0]));
}

static BOOL promiseDestination(NSURL *url, NSURL *expected, NSURL *directory) {
    return expected && exactFixtureURL(url, expected) && fixtureNode(directory, S_IFDIR);
}

// Synthetic 640x360 surface, aspect fitted inside an explicit local test view.
// NSView supplies window -> flipped-view conversion, including on Retina.
static NSRect picture(NSRect bounds) {
    NSRect area = NSInsetRect(bounds, 28, 54);
    if (NSIsEmptyRect(area)) return NSZeroRect;
    CGFloat scale = fmin(NSWidth(area) / 640, NSHeight(area) / 360);
    CGFloat w = 640 * scale, h = 360 * scale;
    return NSMakeRect(NSMidX(area) - w / 2, NSMidY(area) - h / 2, w, h);
}

static BOOL map(NSRect image, NSPoint local, int *x, int *y) {
    if (NSIsEmptyRect(image) || !(local.x >= NSMinX(image) && local.x < NSMaxX(image) &&
        local.y >= NSMinY(image) && local.y < NSMaxY(image))) return NO;
    *x = MIN(639, (int)floor((local.x - NSMinX(image)) * 640 / NSWidth(image)));
    *y = MIN(359, (int)floor((local.y - NSMinY(image)) * 360 / NSHeight(image)));
    return YES;
}

// AppKit can report a different location at mouse-up without an intervening
// draggingUpdated:. Never convert that last unreviewed point to a drop.
static BOOL sameDropPoint(int x, int y, int lastX, int lastY, NSUInteger updates) {
    return updates && x == lastX && y == lastY;
}

@interface GatePromise : UnionDragSource
@property(nonatomic, strong) NSURL *sourceFolder;
@property(nonatomic, strong) NSURL *targetFolder;
@property(nonatomic) NSTimeInterval deadline;
@end

@implementation GatePromise {
    BOOL _localDrop;
    NSUInteger _writes;
    BOOL _endedCopy;
    BOOL _failed;
}
- (void)checkOutcome {
    if (!_endedCopy || _writes != 2) return;
    if (_failed || !verify(self.targetFolder) || !verify(self.sourceFolder))
        finish(1, "FINDER_RECEIPT_WITHOUT_MATCHING_DESTINATION_OR_SOURCE");
    finish(0, "FINDER_PROMISES_COMPLETED DESTINATION_BYTES_MATCH SOURCE_BYTES_UNCHANGED");
}
- (BOOL)ignoreModifierKeysForDraggingSession:(NSDraggingSession *)session { (void)session; return NO; }
- (void)draggingSession:(NSDraggingSession *)session endedAtPoint:(NSPoint)point operation:(NSDragOperation)operation {
    (void)session; (void)point;
    printf("APPKIT_END_OPERATION=%lu\n", (unsigned long)operation);
    if (operation != NSDragOperationCopy) {
        [self cancel];
        if (operation == NSDragOperationNone && verify(self.sourceFolder) && empty(self.targetFolder))
            finish(0, "APPKIT_CANCELLED_NO_DESTINATION_WRITE");
        finish(1, "APPKIT_NON_COPY_OR_UNEXPECTED_DESTINATION_WRITE");
    }
    _endedCopy = YES;
    [self checkOutcome];
}
- (void)filePromiseProvider:(NSFilePromiseProvider *)item writePromiseToURL:(NSURL *)url
          completionHandler:(void (^)(NSError *))complete {
    NSString *name = [self filePromiseProvider:item fileNameForType:item.fileType];
    NSUInteger bit = [name isEqualToString:FileName] ? 1 : [name isEqualToString:DirName] ? 2 : 0;
    NSURL *expected = bit ? [self.targetFolder URLByAppendingPathComponent:name] : nil;
    // In this local-only probe, Finder's first request for the exact fixture
    // destination is the drop. A paired drag requires a peer release instead.
    NSTimeInterval deadline = self.deadline;
    if (!promiseDestination(url, expected, self.targetFolder) ||
        NSProcessInfo.processInfo.systemUptime >= deadline ||
        (!_localDrop && ![self authorizeDropWhile:^BOOL{
            return NSProcessInfo.processInfo.systemUptime < deadline;
        }])) {
        [self cancel];
        complete([NSError errorWithDomain:NSPOSIXErrorDomain code:ECANCELED userInfo:nil]);
        dispatch_async(dispatch_get_main_queue(), ^{ finish(1, "REFUSED_UNEXPECTED_OR_STALE_PROMISE_URL"); });
        return;
    }
    // Provider uses the same serial background queue for both promised roots.
    _localDrop = YES;
    [super filePromiseProvider:item writePromiseToURL:url completionHandler:^(NSError *error) {
        complete(error);
        dispatch_async(dispatch_get_main_queue(), ^{
            printf("PROMISE_COMPLETION=%s\n", error ? "failed" : "success");
            ++self->_writes;
            if (error) self->_failed = YES;
            [self checkOutcome];
        });
    }];
}
@end

@interface GateView : NSView <NSDraggingDestination, NSWindowDelegate>
@property(nonatomic, copy) NSArray<NSURL *> *expected;
@property(nonatomic, strong) NSURL *sourceFolder;
@property(nonatomic, strong) NSURL *targetFolder;
@property(nonatomic, strong) GatePromise *promise;
@property(nonatomic) NSTimeInterval deadline;
@property(nonatomic) BOOL receive;
@end

@implementation GateView {
    NSInteger _sequence;
    NSInteger _boardStamp;
    BOOL _entered;
    BOOL _candidate;
    BOOL _sawSequence;
    NSUInteger _updates;
    int _lastX, _lastY;
    NSRect _entryImage;
    BOOL _pressed;
    BOOL _started;
    NSPoint _down;
}
- (BOOL)isFlipped { return YES; }
- (void)drawRect:(NSRect)dirty {
    (void)dirty;
    [NSColor.windowBackgroundColor setFill];
    NSRectFill(self.bounds);
    [NSColor.systemBlueColor setFill];
    NSRectFill(picture(self.bounds));
    [(_receive ? @"Drag both Source items from Finder into the blue picture" : @"Press in blue, drag both promises into Destination in Finder")
        drawAtPoint:NSMakePoint(14, 14) withAttributes:@{NSForegroundColorAttributeName:NSColor.labelColor}];
}
- (void)setFrameSize:(NSSize)size {
    _candidate = _entered = _pressed = NO;
    [super setFrameSize:size];
    self.needsDisplay = YES;
}
- (BOOL)windowShouldClose:(NSWindow *)window {
    (void)window;
    _candidate = _entered = _pressed = NO;
    [self.promise cancel];
    finish(1, "GATE_CLOSED_WITHOUT_DESTINATION_PASS");
    return NO;
}
- (void)windowDidResignKey:(NSNotification *)note {
    (void)note;
    // An outbound AppKit drag legitimately leaves for Finder once started.
    _pressed = NO;
}
- (NSDragOperation)sampleEntering:(id<NSDraggingInfo>)sender {
    int x, y;
    if (!_candidate || sender.draggingSequenceNumber != _sequence || sender.draggingDestinationWindow != self.window ||
        !NSEqualRects(picture(self.bounds), _entryImage) || NSProcessInfo.processInfo.systemUptime >= self.deadline)
        return NSDragOperationNone;
    if (!map(_entryImage, [self convertPoint:sender.draggingLocation fromView:nil], &x, &y)) return NSDragOperationNone;
    _candidate = NO;
    if (!(sender.draggingSourceOperationMask & NSDragOperationCopy)) return NSDragOperationNone;
    NSPasteboard *board = sender.draggingPasteboard;
    NSInteger before = board.changeCount;
    NSArray<NSURL *> *got = dragSelection(board, sender.draggingSourceOperationMask);
    if (board.changeCount != before || !matchesFixture(got, self.expected)) return NSDragOperationNone;
    _boardStamp = before;
    _entered = YES;
    _lastX = x;
    _lastY = y;
    printf("FINDER_ENTER_IMAGE_X=%d Y=%d\n", x, y);
    return NSDragOperationCopy;
}
- (NSDragOperation)draggingEntered:(id<NSDraggingInfo>)sender {
    NSInteger next = sender.draggingSequenceNumber;
    if (!_receive || (_sawSequence && next <= _sequence)) return NSDragOperationNone;
    _sawSequence = YES;
    _sequence = next;
    _entered = NO;
    _candidate = YES;
    _updates = 0;
    _entryImage = picture(self.bounds);
    return [self sampleEntering:sender];
}
- (BOOL)currentDrop:(id<NSDraggingInfo>)sender x:(int *)x y:(int *)y {
    if (!_entered || NSProcessInfo.processInfo.systemUptime >= self.deadline ||
        sender.draggingDestinationWindow != self.window || sender.draggingSequenceNumber != _sequence ||
        !(sender.draggingSourceOperationMask & NSDragOperationCopy) ||
        sender.draggingPasteboard.changeCount != _boardStamp ||
        !NSEqualRects(picture(self.bounds), _entryImage) ||
        !map(_entryImage, [self convertPoint:sender.draggingLocation fromView:nil], x, y)) {
        _entered = NO;
        return NO;
    }
    return YES;
}
- (NSDragOperation)draggingUpdated:(id<NSDraggingInfo>)sender {
    int x, y;
    if (_candidate) return [self sampleEntering:sender];
    if (![self currentDrop:sender x:&x y:&y]) return NSDragOperationNone;
    if (x != _lastX || y != _lastY) ++_updates;
    _lastX = x;
    _lastY = y;
    return NSDragOperationCopy;
}
- (BOOL)wantsPeriodicDraggingUpdates { return NO; }
- (void)draggingExited:(id<NSDraggingInfo>)sender {
    if (!sender || sender.draggingSequenceNumber == _sequence) {
        if (_entered) puts("FINDER_LEFT_BEFORE_DROP");
        _candidate = _entered = NO;
    }
}
- (void)draggingEnded:(id<NSDraggingInfo>)sender { [self draggingExited:sender]; }
- (BOOL)acceptFinalPoint:(id<NSDraggingInfo>)sender {
    int x, y;
    if (![self currentDrop:sender x:&x y:&y] || !fixtureRoots(self.expected) ||
        !sameDropPoint(x, y, _lastX, _lastY, _updates)) {
        _entered = NO;
        return NO;
    }
    return YES;
}
- (BOOL)prepareForDragOperation:(id<NSDraggingInfo>)sender {
    return [self acceptFinalPoint:sender];
}
- (BOOL)performDragOperation:(id<NSDraggingInfo>)sender {
    if (![self acceptFinalPoint:sender]) return NO;
    _entered = NO;
    printf("FINDER_DROP_IMAGE_X=%d Y=%d MAPPED_MOVES=%lu\n", _lastX, _lastY, (unsigned long)_updates);
    // Return the AppKit receipt before stopping. Receiving records only the
    // gesture; there is deliberately no Windows effect or local file write.
    dispatch_async(dispatch_get_main_queue(), ^{
        if (!verify(self.sourceFolder) || !empty(self.targetFolder)) finish(1, "FINDER_SOURCE_OR_DESTINATION_CHANGED");
        finish(0, "FINDER_DROP_RECEIPT_ONLY SOURCE_BYTES_UNCHANGED");
    });
    return YES;
}
- (void)mouseDown:(NSEvent *)event {
    _down = [self convertPoint:event.locationInWindow fromView:nil];
    _pressed = !_receive && !_started && event.window == self.window && event.clickCount == 1 &&
        NSPointInRect(_down, picture(self.bounds));
}
- (void)mouseUp:(NSEvent *)event { (void)event; _pressed = NO; }
- (void)mouseDragged:(NSEvent *)event {
    NSPoint now = [self convertPoint:event.locationInWindow fromView:nil];
    NSEventModifierFlags conflicting = NSEventModifierFlagOption | NSEventModifierFlagControl |
        NSEventModifierFlagCommand | NSEventModifierFlagShift;
    if (!_pressed || _started || event.type != NSEventTypeLeftMouseDragged || NSApp.currentEvent != event ||
        event.window != self.window || NSEvent.pressedMouseButtons != 1 || (event.modifierFlags & conflicting) ||
        NSProcessInfo.processInfo.systemUptime >= self.deadline || !NSPointInRect(now, picture(self.bounds))) {
        _pressed = NO;
        return;
    }
    if (hypot(now.x - _down.x, now.y - _down.y) < 4) return;
    _pressed = NO;
    _started = YES;
    NSMutableArray<NSDraggingItem *> *items = [NSMutableArray arrayWithCapacity:2];
    for (NSFilePromiseProvider *item in self.promise.items) {
        NSDraggingItem *image = [[NSDraggingItem alloc] initWithPasteboardWriter:item];
        NSImage *icon = [NSWorkspace.sharedWorkspace iconForFile:[(NSURL *)item.userInfo path]];
        [image setDraggingFrame:NSMakeRect(now.x - 16, now.y - 16, 32, 32) contents:icon];
        [items addObject:image];
    }
    // The local AppKit dispatch retains exactly this physical event. There is
    // no queued NSEvent, synthetic event, or restarted mouse gesture.
    @try {
        NSDraggingSession *session = [self beginDraggingSessionWithItems:items event:event source:self.promise];
        if (!session) finish(1, "APPKIT_REFUSED_ORIGINAL_GESTURE");
        puts("APPKIT_SESSION_STARTED_FROM_CURRENT_LEFT_DRAG (not a destination pass)");
    } @catch (NSException *exception) {
        finish(1, "APPKIT_EXCEPTION_STARTING_ORIGINAL_GESTURE");
    }
}
@end

static NSURL *testAlias(NSURL *url) {
    NSString *path = url.path;
    assert([path hasPrefix:@"/private/var/"] || [path hasPrefix:@"/private/tmp/"]);
    return [NSURL fileURLWithPath:[path substringFromIndex:[@"/private" length]]];
}

static void checkFixturePaths(NSURL *temporaryDirectory) {
    NSFileManager *fs = NSFileManager.defaultManager;
    NSURL *temp = canonicalLocalDirectory(temporaryDirectory);
    assert(temp);
    NSURL *root = [temp URLByAppendingPathComponent:NSUUID.UUID.UUIDString isDirectory:YES];
    NSURL *source = [root URLByAppendingPathComponent:@"Source" isDirectory:YES];
    NSURL *file = [source URLByAppendingPathComponent:FileName];
    NSURL *folder = [source URLByAppendingPathComponent:DirName isDirectory:YES];
    NSURL *elsewhere = [root URLByAppendingPathComponent:FileName];
    NSURL *target = [root URLByAppendingPathComponent:@"Destination" isDirectory:YES];
    NSURL *requested = [target URLByAppendingPathComponent:FileName];
    assert([fs createDirectoryAtURL:folder withIntermediateDirectories:YES attributes:nil error:NULL]);
    assert([fs createDirectoryAtURL:target withIntermediateDirectories:NO attributes:nil error:NULL]);
    assert([FileText writeToURL:file atomically:NO encoding:NSUTF8StringEncoding error:NULL]);
    assert([FileText writeToURL:elsewhere atomically:NO encoding:NSUTF8StringEncoding error:NULL]);
    NSArray<NSURL *> *expected = @[file, folder];
    NSURL *alias = testAlias(file);
    assert(![alias.path isEqualToString:file.path]);
    struct stat original, systemAlias;
    assert(!lstat(file.fileSystemRepresentation, &original) && !lstat(alias.fileSystemRepresentation, &systemAlias));
    assert(original.st_dev == systemAlias.st_dev && original.st_ino == systemAlias.st_ino);
    assert(matchesFixture(expected, expected));
    assert(matchesFixture(@[testAlias(folder), alias], expected));
    assert(!matchesFixture(@[elsewhere, folder], expected));
    assert(!matchesFixture(@[file, alias], expected));
    NSURLComponents *remote = [NSURLComponents componentsWithURL:file resolvingAgainstBaseURL:NO];
    remote.host = @"example.invalid";
    assert(!matchesFixture(@[remote.URL, folder], expected));
    assert(promiseDestination(testAlias(requested), requested, target));
    assert(!promiseDestination(elsewhere, requested, target));
    assert([fs removeItemAtURL:target error:NULL]);
    assert([fs createSymbolicLinkAtURL:target withDestinationURL:source error:NULL]);
    assert(!promiseDestination(requested, requested, target));
    assert([fs removeItemAtURL:file error:NULL]);
    assert([fs createSymbolicLinkAtURL:file withDestinationURL:elsewhere error:NULL]);
    assert(!matchesFixture(@[alias, testAlias(folder)], expected));
    assert([fs removeItemAtURL:file error:NULL]);
    assert([FileText writeToURL:file atomically:NO encoding:NSUTF8StringEncoding error:NULL]);
    NSURL *moved = [root URLByAppendingPathComponent:@"Moved" isDirectory:YES];
    assert([fs moveItemAtURL:source toURL:moved error:NULL]);
    assert([fs createSymbolicLinkAtURL:source withDestinationURL:moved error:NULL]);
    assert(!matchesFixture(expected, expected));
    assert([fs removeItemAtURL:root error:NULL]);
}

int main(int argc, const char *argv[]) {
    if (argc == 3 && !strcmp(argv[1], "--check-fixture-paths")) {
        @autoreleasepool {
            checkFixturePaths([NSURL fileURLWithFileSystemRepresentation:argv[2] isDirectory:YES relativeToURL:nil]);
        }
        return 0;
    }
    if (argc != 2) finish(2, "usage: union-drag-gate-macos receive|promise");
    if (!strcmp(argv[1], "--check-map")) {
        int x, y;
        NSRect image = picture(NSMakeRect(0, 0, 696, 500));
        assert(map(image, NSMakePoint(NSMinX(image), NSMinY(image)), &x, &y) && x == 0 && y == 0);
        assert(map(image, NSMakePoint(NSMidX(image), NSMidY(image)), &x, &y) && x == 320 && y == 180);
        assert(sameDropPoint(x, y, 320, 180, 1));
        assert(!sameDropPoint(x, y, 320, 180, 0));
        assert(!sameDropPoint(x, y, 321, 180, 1));
        assert(!sameDropPoint(x, y, 320, 179, 1));
        assert(!map(image, NSMakePoint(NSMaxX(image), NSMidY(image)), &x, &y));
        assert(!map(image, NSMakePoint(NSMidX(image), NSMinY(image) - 1), &x, &y));
        assert(!map(NSZeroRect, NSZeroPoint, &x, &y));
        return 0;
    }
    BOOL receive = !strcmp(argv[1], "receive");
    if (!receive && strcmp(argv[1], "promise")) finish(2, "usage: union-drag-gate-macos receive|promise");
    @autoreleasepool {
        NSFileManager *fs = NSFileManager.defaultManager;
        NSURL *temp = canonicalLocalDirectory(fs.temporaryDirectory);
        if (!temp) finish(1, "local temporary volume required");
        NSURL *root = [temp URLByAppendingPathComponent:[@"UnionDragGate-" stringByAppendingString:NSUUID.UUID.UUIDString] isDirectory:YES];
        NSURL *source = [root URLByAppendingPathComponent:@"Source" isDirectory:YES];
        NSURL *target = [root URLByAppendingPathComponent:@"Destination" isDirectory:YES];
        NSURL *file = [source URLByAppendingPathComponent:FileName];
        NSURL *dir = [source URLByAppendingPathComponent:DirName isDirectory:YES];
        if (![fs createDirectoryAtURL:root withIntermediateDirectories:NO attributes:@{NSFilePosixPermissions:@0700} error:NULL] ||
            ![fs createDirectoryAtURL:dir withIntermediateDirectories:YES attributes:nil error:NULL] ||
            ![fs createDirectoryAtURL:target withIntermediateDirectories:NO attributes:nil error:NULL] ||
            ![FileText writeToURL:file atomically:NO encoding:NSUTF8StringEncoding error:NULL] ||
            ![DirText writeToURL:[dir URLByAppendingPathComponent:Nested] atomically:NO encoding:NSUTF8StringEncoding error:NULL])
            finish(1, "cannot create disposable fixture");
        setvbuf(stdout, NULL, _IOLBF, 0);
        printf("DISPOSABLE_SOURCE=%s\nDISPOSABLE_DESTINATION=%s\n", source.fileSystemRepresentation, target.fileSystemRepresentation);
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 696, 490)
            styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskResizable
            backing:NSBackingStoreBuffered defer:NO];
        GateView *view = [[GateView alloc] initWithFrame:window.contentView.bounds];
        view.receive = receive;
        view.expected = @[file, dir];
        view.sourceFolder = source;
        view.targetFolder = target;
        view.deadline = NSProcessInfo.processInfo.systemUptime + Budget;
        if (receive) {
            [view registerForDraggedTypes:@[NSPasteboardTypeFileURL]];
        } else {
            GatePromise *promise = [[GatePromise alloc] initWithStagedRoots:view.expected];
            if (!promise) finish(1, "could not create native file promise providers");
            promise.sourceFolder = source;
            promise.targetFolder = target;
            promise.deadline = view.deadline;
            view.promise = promise;
        }
        window.title = receive ? @"Union Finder Receive Gate (local only)" : @"Union Finder Promise Gate (local only)";
        window.contentView = view;
        window.delegate = view;
        [window center];
        [window makeKeyAndOrderFront:nil];
        [NSApp activate];
        GatePromise *promise = view.promise;
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(Budget * NSEC_PER_SEC)),
            dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{ [promise cancel]; });
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)((Budget + 5) * NSEC_PER_SEC)),
            dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{ finish(124, "TIMEOUT_WITHOUT_GATE_RESULT"); });
        [NSApp run];
    }
    return 1;
}
