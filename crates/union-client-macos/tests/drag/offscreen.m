#import "../../native/drag.m"
#include <assert.h>
#include <dispatch/dispatch.h>
#include <stdlib.h>
#include <string.h>

static NSError *writePromise(UnionDragSource *source, NSFilePromiseProvider *item, NSURL *destination) {
    __block unsigned completed = 0;
    __block NSError *result = nil;
    [[source operationQueueForFilePromiseProvider:item] addOperationWithBlock:^{
        [source filePromiseProvider:item writePromiseToURL:destination completionHandler:^(NSError *error) {
            assert(!NSThread.isMainThread);
            ++completed;
            result = error;
        }];
    }];
    [[source operationQueueForFilePromiseProvider:item] waitUntilAllOperationsAreFinished];
    assert(completed == 1);
    return result;
}

// Exercise the real promise adapter with roots verified by the Rust drag lane.
// This helper has no NSApplication, window, drag session or pasteboard access.
static int stagedProbe(const char *argv[]) {
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_SEC),
                   dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{ _Exit(124); });
    NSURL *file = [NSURL fileURLWithFileSystemRepresentation:argv[2] isDirectory:NO relativeToURL:nil];
    NSURL *folder = [NSURL fileURLWithFileSystemRepresentation:argv[3] isDirectory:YES relativeToURL:nil];
    NSURL *parent = [NSURL fileURLWithFileSystemRepresentation:argv[4] isDirectory:YES relativeToURL:nil];
    UnionDragSource *source = [[UnionDragSource alloc] initWithStagedRoots:@[file, folder]];
    assert(source.items.count == 2);
    assert([source operationForContext:NSDraggingContextOutsideApplication] == NSDragOperationCopy);
    NSURL *early = [parent URLByAppendingPathComponent:@"early"];
    assert(writePromise(source, source.items[0], early).code == ECANCELED);
    assert(![NSFileManager.defaultManager fileExistsAtPath:early.path]);
    puts("prepared");
    fflush(stdout);
    char command[16];
    assert(fgets(command, sizeof(command), stdin));
    BOOL commit = !strcmp(command, "commit\n");
    assert(commit || !strcmp(command, "cancel\n"));
    if (commit) {
        assert([source authorizeDrop]);
    } else {
        [source cancel];
        assert(![source authorizeDrop]);
    }
    for (NSFilePromiseProvider *item in source.items) {
        NSString *name = [source filePromiseProvider:item fileNameForType:item.fileType];
        NSURL *requested = [parent URLByAppendingPathComponent:name];
        NSError *receipt = writePromise(source, item, requested);
        assert(commit ? !receipt : receipt.code == ECANCELED);
    }
    puts(commit ? "copied" : "cancelled");
    return 0;
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        if (argc == 5 && !strcmp(argv[1], "--staged")) return stagedProbe(argv);
        assert(argc == 2);
        NSFileManager *fs = NSFileManager.defaultManager;
        NSURL *parent = [NSURL fileURLWithFileSystemRepresentation:argv[1] isDirectory:YES relativeToURL:nil];
        NSURL *temp = [parent URLByAppendingPathComponent:NSUUID.UUID.UUIDString isDirectory:YES];
        NSURL *stage = [temp URLByAppendingPathComponent:@"stage" isDirectory:YES];
        NSURL *dir = [stage URLByAppendingPathComponent:@"資料" isDirectory:YES];
        NSURL *file = [stage URLByAppendingPathComponent:@"résumé.txt" isDirectory:NO];
        NSURL *nested = [dir URLByAppendingPathComponent:@"nested" isDirectory:NO];
        assert([fs createDirectoryAtURL:dir withIntermediateDirectories:YES attributes:nil error:NULL]);
        assert([@"file" writeToURL:file atomically:NO encoding:NSUTF8StringEncoding error:NULL]);
        assert([@"directory" writeToURL:nested atomically:NO encoding:NSUTF8StringEncoding error:NULL]);

        NSPasteboard *board = NSPasteboard.pasteboardWithUniqueName;
        assert(board && ![board.name isEqualToString:NSPasteboardNameGeneral]);
        assert(dragSelection(nil, NSDragOperationCopy) == nil);
        assert(([board writeObjects:@[file, dir]]));
        assert(dragSelection(board, NSDragOperationMove) == nil);
        NSArray<NSURL *> *selection = dragSelection(board, NSDragOperationCopy | NSDragOperationMove);
        assert(selection.count == 2);
        assert([selection[0].lastPathComponent.precomposedStringWithCanonicalMapping isEqualToString:@"résumé.txt"]);
        assert([selection[1].lastPathComponent isEqualToString:@"資料"]);
        [board clearContents];
        assert(([board writeObjects:@[file, @"not a file URL"]]));
        assert(dragSelection(board, NSDragOperationCopy) == nil);
        [board releaseGlobally];

        UnionDragSource *source = [[UnionDragSource alloc] initWithStagedRoots:@[file, dir]];
        assert(source.items.count == 2);
        assert([source filePromiseProvider:source.items[0] fileNameForType:@"public.data"] &&
               [[source filePromiseProvider:source.items[0] fileNameForType:@"public.data"] isEqualToString:@"résumé.txt"]);
        assert([source operationForContext:NSDraggingContextOutsideApplication] == NSDragOperationCopy);
        assert([source operationForContext:NSDraggingContextWithinApplication] == NSDragOperationNone);
        NSURL *target = [temp URLByAppendingPathComponent:@"requested.txt"];
        NSURL *folder = [temp URLByAppendingPathComponent:@"requested-directory"];
        UnionDragSource *other = [[UnionDragSource alloc] initWithStagedRoots:@[file, dir]];
        assert([source authorizeDrop]);
        assert(writePromise(source, other.items[0], target).code == ECANCELED);
        assert(![fs fileExistsAtPath:target.path]);
        assert(!writePromise(source, source.items[0], target));
        NSURL *duplicate = [temp URLByAppendingPathComponent:@"duplicate"];
        assert(writePromise(source, source.items[0], duplicate).code == ECANCELED);
        assert(![fs fileExistsAtPath:duplicate.path]);
        assert(!writePromise(source, source.items[1], folder));
        assert(![source authorizeDrop]);
        assert([[NSString stringWithContentsOfURL:target encoding:NSUTF8StringEncoding error:NULL] isEqualToString:@"file"]);
        assert([[NSString stringWithContentsOfURL:[folder URLByAppendingPathComponent:@"nested"] encoding:NSUTF8StringEncoding error:NULL] isEqualToString:@"directory"]);
        assert([other authorizeDrop]);
        assert(writePromise(other, other.items[0], target).code == EEXIST);
        [other cancel];
        assert(writePromise(other, other.items[1], duplicate).code == ECANCELED);
        assert([[NSString stringWithContentsOfURL:target encoding:NSUTF8StringEncoding error:NULL] isEqualToString:@"file"]);
        [source cancel];
        NSURL *late = [temp URLByAppendingPathComponent:@"late"];
        assert(writePromise(source, source.items[0], late));
        assert(![fs fileExistsAtPath:late.path]);
        assert([[NSString stringWithContentsOfURL:file encoding:NSUTF8StringEncoding error:NULL] isEqualToString:@"file"]);
        assert([fs fileExistsAtPath:nested.path]);
        assert([fs contentsOfDirectoryAtPath:temp.path error:NULL].count == 3);
        assert([fs removeItemAtURL:temp error:NULL]);
    }
    return 0;
}
