#define UNION_FILES_TEST 1
#import "../../native/files.m"
#include <assert.h>
#include <fcntl.h>
#include <unistd.h>

static bool collect(void *ctx, const char *path) {
    NSMutableArray *out = (__bridge NSMutableArray *)ctx;
    [out addObject:[NSString stringWithUTF8String:path]];
    return true;
}

static bool allowed(const void *flag) { return *(const bool *)flag; }

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        void *panel = union_files_panel();
        assert(panel);
        UnionFilesPanel *owner = (__bridge UnionFilesPanel *)panel;
        assert(!owner.window.isVisible);
        [owner.buttons[0] performClick:nil];
        assert(union_files_panel_action(panel) == 0);
        union_files_panel_update(panel, "Accept 2 copied items?", 2);
        [owner.buttons[1] performClick:nil];
        assert(union_files_panel_action(panel) == 2);
        assert([owner.status.stringValue isEqualToString:@"Accept 2 copied items?"]);
        union_files_panel_close(panel);

        NSPasteboard *board = NSPasteboard.pasteboardWithUniqueName;
        assert(board && ![board.name isEqualToString:NSPasteboardNameGeneral]);
        NSMutableArray *paths = [NSMutableArray array];
        void *surface = (__bridge void *)board;
        void *output = (__bridge void *)paths;
        [board clearContents];
        [board setString:@"synthetic text" forType:NSPasteboardTypeString];
        assert(!readFileSelection(board, board.changeCount, 4, collect, output, nil));
        assert(paths.count == 0);
        assert(argc == 2);
        NSFileManager *fs = NSFileManager.defaultManager;
        NSString *scratch = [fs stringWithFileSystemRepresentation:argv[1] length:strlen(argv[1])];
        NSString *dir = [scratch stringByAppendingPathComponent:NSUUID.UUID.UUIDString];
        assert(dir);
        assert([fs createDirectoryAtPath:dir withIntermediateDirectories:NO attributes:nil error:NULL]);
        NSString *folder = [dir stringByAppendingPathComponent:@"資料"];
        NSString *file = [dir stringByAppendingPathComponent:@"résumé.txt"];
        assert([fs createDirectoryAtPath:folder withIntermediateDirectories:NO attributes:nil error:NULL]);
        int leaf = open(file.fileSystemRepresentation, O_WRONLY | O_CREAT | O_EXCL, 0600);
        assert(leaf >= 0 && close(leaf) == 0);
        const char *files[] = {file.fileSystemRepresentation, folder.fileSystemRepresentation};
        bool permitted = false;
        assert(!union_files_publish(surface, files, 2, allowed, &permitted));
        assert([[board stringForType:NSPasteboardTypeString] isEqualToString:@"synthetic text"]);
        permitted = true;
        assert(union_files_publish(surface, files, 2, allowed, &permitted));
        assert(!readFileSelection(board, board.changeCount, 1, collect, output, nil));
        assert(paths.count == 0);
        assert(readFileSelection(board, board.changeCount, 2, collect, output, nil));
        assert([[paths[0] precomposedStringWithCanonicalMapping] isEqualToString:file]);
        assert([paths[1] isEqualToString:folder]);
        [paths removeAllObjects];
        panel = union_files_panel();
        assert(panel && union_files_begin_read(panel, surface));
        uint32_t outcome = 0;
        for (NSUInteger i = 0; i < 250 && outcome == 0; ++i) {
            outcome = union_files_finish_read(panel, true, collect, output);
            if (!outcome) [NSThread sleepForTimeInterval:0.004];
        }
        assert(outcome == 1 && paths.count == 2);
        union_files_panel_close(panel);
        [board releaseGlobally];
        assert([fs removeItemAtPath:dir error:NULL]);
    }
    return 0;
}
