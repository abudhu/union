// Exercise native clipboard reads/writes without touching the general pasteboard.
#import "../../native/clipboard.m"
#include <assert.h>

static NSData *imageData(CFStringRef type) {
    static const unsigned char pixels[] = {255, 0, 0, 255, 0, 255, 0, 255};
    CGDataProviderRef data = CGDataProviderCreateWithData(NULL, pixels, sizeof(pixels), NULL);
    CGColorSpaceRef colors = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGImageRef image = CGImageCreate(2, 1, 8, 32, 8, colors,
        kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast, data, NULL, false, kCGRenderingIntentDefault);
    NSMutableData *result = [NSMutableData data];
    CGImageDestinationRef dst = CGImageDestinationCreateWithData((__bridge CFMutableDataRef)result, type, 1, NULL);
    CGImageDestinationAddImage(dst, image, NULL);
    assert(CGImageDestinationFinalize(dst));
    CFRelease(dst);
    CGImageRelease(image);
    CGColorSpaceRelease(colors);
    CGDataProviderRelease(data);
    return result;
}

static void seed(NSPasteboard *board, NSPasteboardType type, NSData *data) {
    NSPasteboardItem *item = [NSPasteboardItem new];
    assert([item setData:data forType:type]);
    [board prepareForNewContentsWithOptions:NSPasteboardContentsCurrentHostOnly];
    assert([board writeObjects:@[item]]);
}

static bool copy(void *context, uint32_t w, uint32_t h, const uint8_t *bytes, size_t len) {
    static const uint8_t expected[] = {255, 0, 0, 255, 0, 255, 0, 255};
    assert(w == 2 && h == 1 && len == sizeof(expected) && !memcmp(bytes, expected, len));
    ++*(unsigned *)context;
    return true;
}

static bool allowed(const void *context) { return *(const bool *)context; }

static bool sample(void *owner, uint64_t *counter, unsigned *count) {
    return union_clipboard_image_read(owner, 1024 * 1024, 4096, 4 * 1024 * 1024, counter, copy, count);
}

static void waitForRead(void) {
    assert(dispatch_group_wait(imageReads, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC)) == 0);
}

int main(void) {
    @autoreleasepool {
        NSPasteboard *board = [NSPasteboard pasteboardWithUniqueName];
        assert(board);
        @try {
            NSData *png = imageData(CFSTR("public.png"));
            NSData *tiff = imageData(CFSTR("public.tiff"));
            seed(board, NSPasteboardTypePNG, png);
            uint64_t baseline = 0, counter = 0;
            unsigned copies = 0;
            void *owner = startOwner(^{ return board; }, &baseline, YES);
            assert(owner && baseline == (uint64_t)board.changeCount);
            NSPasteboardItem *mixed = [NSPasteboardItem new];
            assert([mixed setData:tiff forType:NSPasteboardTypeTIFF]);
            assert([mixed setString:@"do not share as text" forType:NSPasteboardTypeString]);
            [board prepareForNewContentsWithOptions:NSPasteboardContentsCurrentHostOnly];
            assert([board writeObjects:@[mixed]]);
            UnionRead *text = [UnionRead new];
            text.count = board.changeCount;
            loadText(text, board, 32 * 1024);
            assert(text.valid && text.excluded && text.data == nil);
            assert(!sample(owner, &counter, &copies));
            waitForRead();
            assert(sample(owner, &counter, &copies) && copies == 1 && counter != baseline);
            seed(board, NSPasteboardTypePNG, png);
            bool permit = true;
            uint64_t before = (uint64_t)board.changeCount;
            assert(!union_clipboard_write(owner, counter, png.bytes, png.length, &counter, allowed, &permit));
            assert((uint64_t)board.changeCount == before);
            permit = false;
            assert(!union_clipboard_write(owner, before, png.bytes, png.length, &counter, allowed, &permit));
            assert((uint64_t)board.changeCount == before);
            permit = true;
            assert(union_clipboard_write(owner, before, png.bytes, png.length, &counter, allowed, &permit));
            assert(counter != before && [board.types containsObject:remoteImage]);
            assert([[board dataForType:NSPasteboardTypePNG] isEqual:png]);
            assert(!sample(owner, &counter, &copies));
            waitForRead();
            assert(sample(owner, &counter, &copies) && copies == 1);
            seed(board, NSPasteboardTypePNG, png);
            assert(!sample(owner, &counter, &copies));
            union_clipboard_stop(owner);
            waitForRead();
            owner = startOwner(^{ return board; }, &baseline, YES);
            assert(owner && baseline == (uint64_t)board.changeCount && copies == 1);
            union_clipboard_stop(owner);
        } @finally { [board releaseGlobally]; }
    }
    return 0;
}
