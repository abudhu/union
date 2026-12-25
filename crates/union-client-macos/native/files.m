// Native clipboard file objects and explicit main-thread controls. No callbacks
// or file paths are retained by the view, and no automatic clipboard sampling.
#import <AppKit/AppKit.h>
#include <limits.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#import <dispatch/dispatch.h>

@interface UnionFileRead : NSObject
@property(atomic) BOOL finished;
@property(atomic) BOOL cancelled;
@property(atomic) NSArray<NSString *> *paths;
@end
@implementation UnionFileRead
@end

@interface UnionFilesPanel : NSObject <NSWindowDelegate>
@property(nonatomic) NSPanel *window;
@property(nonatomic) NSTextField *status;
@property(nonatomic) NSArray<NSButton *> *buttons;
@property(nonatomic) uint32_t action;
@property(nonatomic) UnionFileRead *read;
@end

@implementation UnionFilesPanel
- (void)pressed:(NSButton *)button {
    if (self.action == 0) self.action = (uint32_t)button.tag;
}
- (void)windowWillClose:(NSNotification *)notification {
    (void)notification;
    self.action = 6;
}
@end

void *union_files_panel(void) {
    @try {
        @autoreleasepool {
            if (![NSThread isMainThread]) return NULL;
            UnionFilesPanel *owner = [UnionFilesPanel new];
            NSPanel *window = [[NSPanel alloc] initWithContentRect:NSMakeRect(0, 0, 430, 188)
                styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable backing:NSBackingStoreBuffered defer:NO];
            window.title = @"Union File Clipboard";
            window.releasedWhenClosed = NO;
            window.delegate = owner;
            owner.window = window;
            NSTextField *status = [NSTextField wrappingLabelWithString:@"Waiting for matching file sharing permission…"];
            status.frame = NSMakeRect(14, 112, 402, 64);
            [window.contentView addSubview:status];
            owner.status = status;
            NSArray<NSString *> *titles = @[@"Send copied files", @"Accept incoming files", @"Cancel sending", @"Cancel receiving", @"Put received files on clipboard"];
            NSMutableArray<NSButton *> *buttons = [NSMutableArray arrayWithCapacity:titles.count];
            for (NSUInteger i = 0; i < titles.count; ++i) {
                NSButton *button = [NSButton buttonWithTitle:titles[i] target:owner action:@selector(pressed:)];
                button.tag = (NSInteger)i + 1;
                button.enabled = NO;
                button.frame = i == 4 ? NSMakeRect(14, 8, 402, 26) : NSMakeRect(14 + (i % 2) * 202, 74 - (i / 2) * 32, 198, 26);
                [window.contentView addSubview:button];
                [buttons addObject:button];
            }
            owner.buttons = buttons;
            [window center];
#ifndef UNION_FILES_TEST
            [window orderFront:nil];
#endif
            return (__bridge_retained void *)owner;
        }
    } @catch (NSException *exception) { return NULL; }
}

void union_files_panel_close(void *panel) {
    @try {
        @autoreleasepool {
            UnionFilesPanel *owner = (__bridge_transfer UnionFilesPanel *)panel;
            owner.read.cancelled = YES;
            owner.window.delegate = nil;
            [owner.window close];
        }
    } @catch (NSException *exception) { }
}

uint32_t union_files_panel_action(void *panel) {
    @try {
        UnionFilesPanel *owner = (__bridge UnionFilesPanel *)panel;
        uint32_t action = owner.action;
        owner.action = 0;
        return action;
    } @catch (NSException *exception) { return 6; }
}

void union_files_panel_update(void *panel, const char *label, uint32_t flags) {
    @try {
        @autoreleasepool {
            UnionFilesPanel *owner = (__bridge UnionFilesPanel *)panel;
            NSString *text = [NSString stringWithUTF8String:label];
            if (text && ![owner.status.stringValue isEqualToString:text]) owner.status.stringValue = text;
            for (NSButton *button in owner.buttons) button.enabled = (flags & (1u << (button.tag - 1))) != 0;
        }
    } @catch (NSException *exception) { }
}

static NSPasteboard *boardFor(void *board) {
    return board ? (__bridge NSPasteboard *)board : NSPasteboard.generalPasteboard;
}

static bool readFileSelection(NSPasteboard *board, NSInteger generation, size_t cap,
    bool (*item)(void *, const char *), void *ctx, UnionFileRead *job) {
    @try {
        @autoreleasepool {
            if (!board || job.cancelled || board.changeCount != generation) return false;
            NSArray<NSPasteboardType> *types = board.types;
            if ([types containsObject:@"org.nspasteboard.ConcealedType"] ||
                [types containsObject:@"org.nspasteboard.TransientType"] ||
                [types containsObject:@"de.petermaurer.TransientPasteboardType"]) return false;
            NSArray<NSPasteboardItem *> *items = board.pasteboardItems;
            if (items.count == 0 || items.count > cap) return false;
            for (NSPasteboardItem *entry in items) {
                if (job.cancelled || board.changeCount != generation) return false;
                NSString *value = [entry stringForType:NSPasteboardTypeFileURL];
                NSURL *url = value ? [NSURL URLWithString:value] : nil;
                if (!url.isFileURL || (url.host.length && ![url.host isEqualToString:@"localhost"])) return false;
                const char *path = url.fileSystemRepresentation;
                if (!path || path[0] != '/' || !item(ctx, path)) return false;
            }
            return !job.cancelled && board.changeCount == generation;
        }
    } @catch (NSException *exception) { return false; }
}

static bool collectPath(void *output, const char *path) {
    NSMutableArray<NSString *> *paths = (__bridge NSMutableArray<NSString *> *)output;
    size_t length = strlen(path);
    if (length >= PATH_MAX) return false;
    NSString *text = [NSFileManager.defaultManager stringWithFileSystemRepresentation:path length:length];
    if (!text) return false;
    [paths addObject:text];
    return true;
}

bool union_files_begin_read(void *panel, void *raw) {
    @try {
        @autoreleasepool {
            UnionFilesPanel *owner = (__bridge UnionFilesPanel *)panel;
            if (owner.read) return false;
            NSPasteboard *board = boardFor(raw);
            if (!board) return false;
            NSInteger generation = board.changeCount;
            UnionFileRead *job = [UnionFileRead new];
            owner.read = job;
            // A provider can stall. No Rust data, callback, owner or UI is
            // retained by this job, so the viewer can retire immediately.
            dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
                @autoreleasepool { @try {
                    NSMutableArray *paths = [NSMutableArray array];
                    if (readFileSelection(board, generation, 1024, collectPath, (__bridge void *)paths, job)) {
                        job.paths = paths;
                    }
                } @catch (NSException *exception) { }
                job.finished = YES; }
            });
            return true;
        }
    } @catch (NSException *exception) { return false; }
}

// 0: no completed job, 1: captured a complete selection, 2: failed.
uint32_t union_files_finish_read(void *panel, bool accept, bool (*item)(void *, const char *), void *context) {
    @try {
        @autoreleasepool {
            UnionFilesPanel *owner = (__bridge UnionFilesPanel *)panel;
            UnionFileRead *job = owner.read;
            if (!accept) { job.cancelled = YES; return 0; }
            if (!job.finished) return 0;
            owner.read = nil;
            if (job.cancelled || !job.paths.count) return 2;
            for (NSString *path in job.paths) {
                if (!item(context, path.fileSystemRepresentation)) return 2;
            }
            return 1;
        }
    } @catch (NSException *exception) { return 2; }
}

bool union_files_publish(void *raw, const char *const *paths, size_t count,
    bool (*allowed)(const void *), const void *context) {
    @try {
        @autoreleasepool {
            if (!count || count > 1024) return false;
            NSMutableArray<NSURL *> *urls = [NSMutableArray arrayWithCapacity:count];
            for (size_t i = 0; i < count; ++i) {
                if (!paths[i] || paths[i][0] != '/') return false;
                NSString *path = [NSFileManager.defaultManager stringWithFileSystemRepresentation:paths[i] length:strlen(paths[i])];
                NSURL *url = path ? [NSURL fileURLWithPath:path] : nil;
                if (!url) return false;
                [urls addObject:url];
            }
            if (!allowed(context)) return false;
            NSPasteboard *board = boardFor(raw);
            if (!board || !allowed(context)) return false;
            NSInteger claim = [board prepareForNewContentsWithOptions:NSPasteboardContentsCurrentHostOnly];
            return board.changeCount == claim && allowed(context) && [board writeObjects:urls];
        }
    } @catch (NSException *exception) { return false; }
}

