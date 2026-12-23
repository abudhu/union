// Live viewer only. The decoded clean aperture is the input coordinate space,
// even when the renderer is presenting a differently sized Metal drawable.
#import <IOSurface/IOSurface.h>
#import <Metal/Metal.h>

typedef NS_ENUM(NSInteger, DisplayMode) { DisplayFit, DisplayPixel, DisplaySharp };
typedef struct {
    DisplayMode mode;
    NSRect bounds, frame; // AppKit points, lower left
    CGFloat scale;
    NSSize source;
    NSRect image; // backing pixels, top left, before clipping to the viewport
    NSPoint pan;  // source pixels relative to centered crop
} DisplayLayout;

static CGFloat pixel_origin(CGFloat viewport, CGFloat pixels, CGFloat *pan) {
    CGFloat centered = floor((viewport - pixels) / 2);
    CGFloat origin = pixels <= viewport ? centered : MAX(viewport - pixels, MIN(0, centered - *pan));
    *pan = centered - origin;
    return origin;
}

static DisplayLayout display_layout(DisplayMode mode, NSRect bounds, CGFloat scale, NSSize source, NSPoint pan) {
    DisplayLayout result = {.mode = mode, .bounds = bounds, .frame = bounds, .scale = scale, .source = source};
    if (!source.width || !source.height) return result;
    CGFloat w = NSWidth(bounds) * scale, h = NSHeight(bounds) * scale;
    CGFloat sx = w / source.width, sy = h / source.height;
    CGFloat width = sx <= sy ? w : source.width * sy;
    CGFloat height = sy <= sx ? h : source.height * sx;
    if (mode == DisplayFit) {
        result.image = NSMakeRect((w - width) / 2, (h - height) / 2, width, height);
        return result; // Existing AVLayerVideoGravityResizeAspect path, no rounding.
    }
    w = round(w); h = round(h);
    if (mode == DisplayPixel) {
        result.image.size = source;
        result.image.origin.x = pixel_origin(w, source.width, &pan.x);
        result.image.origin.y = pixel_origin(h, source.height, &pan.y);
        result.pan = pan;
    } else {
        width = MAX(1, round(width)); height = MAX(1, round(height));
        result.image = NSMakeRect(floor((w - width) / 2), floor((h - height) / 2), width, height);
    }
    NSRect image = result.image;
    result.frame = NSMakeRect(NSMinX(bounds) + NSMinX(image) / scale, NSMaxY(bounds) - NSMaxY(image) / scale,
                              NSWidth(image) / scale, NSHeight(image) / scale);
    return result;
}

static ImagePoint display_point(DisplayLayout d, ImageMap fit, CGFloat x, CGFloat y) {
    if (d.mode == DisplayFit) return fit(NSWidth(d.bounds), NSHeight(d.bounds), d.source.width, d.source.height, x, y);
    if (!(x >= 0 && x <= NSWidth(d.bounds) && y >= 0 && y <= NSHeight(d.bounds))) return (ImagePoint){0};
    // The shared pointer contract admits the closed right and bottom edges.
    // A cropped edge belongs to the last *visible* pixel, not the next hidden one.
    BOOL pixel = d.mode == DisplayPixel;
    x = (pixel && x == NSWidth(d.bounds) ? ceil(x * d.scale) - 1 : x * d.scale) - NSMinX(d.image);
    y = (pixel && y == NSHeight(d.bounds) ? ceil(y * d.scale) - 1 : y * d.scale) - NSMinY(d.image);
    if (!d.source.width || !d.source.height || x < 0 || y < 0 || x > NSWidth(d.image) || y > NSHeight(d.image))
        return (ImagePoint){0};
    if (!pixel) {
        x = x * d.source.width / NSWidth(d.image);
        y = y * d.source.height / NSHeight(d.image);
    }
    return (ImagePoint){(int32_t)MIN(d.source.width - 1, x), (int32_t)MIN(d.source.height - 1, y), 1};
}

#include "sharp_queue.h"

static NSString *const display_defaults = @"UnionViewerDisplay";

// Docked windows store their outer frame, floating ones the titled envelope. A disconnected
// monitor or an unusably small restored frame falls back to the requested half.
static BOOL restore_display_frame(NSDictionary *settings, BOOL right, NSArray<NSScreen *> *screens, Class type,
                                  NSString *title, NSRect *envelope, NSRect *content, NSRect *frame) {
    if (![settings[@"right"] isEqual:@(right)]) return NO;
    NSString *saved = settings[@"frame"];
    if (![saved isKindOfClass:NSString.class]) return NO;
    NSRect candidate = NSRectFromString(saved);
    if (NSWidth(candidate) < [type minFrameWidthWithTitle:title styleMask:viewer_titled_style]) return NO;
    for (NSScreen *screen in screens) {
        NSRect restored, borderless, target = candidate;
        NSRect visible = screen.visibleFrame;
        if ([settings[@"fullHeight"] isEqual:@YES]) {
            if (!NSPointInRect(NSMakePoint(NSMidX(candidate), NSMidY(candidate)), visible)) continue;
            target.origin.y = NSMinY(visible);
            target.size.height = NSHeight(visible);
        }
        BOOL fill = ![settings[@"chrome"] isEqual:@YES] && ![settings[@"fullHeight"] isEqual:@NO];
        if (initial_live_geometry(type, visible, target, fill, &restored, &borderless)) {
            *envelope = target;
            *content = restored;
            *frame = borderless;
            return YES;
        }
    }
    return NO;
}

enum { PanLeft = 10, PanRight, PanUp, PanDown, PanCenter, FullScreen, Geometry, Magnification };

@interface UnionDisplay : NSObject <NSMenuDelegate, NSWindowDelegate> {
@public
    DisplayLayout layout;
    BOOL matched, transitioning, awaitingSource, minimized;
    UnionSharpQueue *sharp;
    CALayer *desktopMask;
@private
    CATextLayer *desktopNotice;
    __weak UnionProbeWindow *viewer;
    BOOL dirty, reattachSharp, remember, titled, rightHalf, fullHeight;
    BOOL fitPending;
    NSRect normalFrame, fitEnvelope, fittedFrame;
    // Keep only a small set of immutable AV candidates. Retaining them keeps
    // their surfaces, and so the compared IDs, from being recycled.
    id avBuffers[3];
    PictureStamp avStamps[3];
    unsigned avNext;
    // The currently visible raster can outlive every submission candidate.
    id avVisible;
    PictureStamp avVisibleStamp;
}
- (BOOL)attach:(UnionProbeWindow *)owner mode:(DisplayMode)mode;
- (NSMenu *)installInMenu:(NSMenu *)main;
- (NSRect)fittingEnvelope;
- (NSRect)fittedFrameIn:(NSRect)envelope style:(NSWindowStyleMask)style;
- (void)recordEnvelope:(NSRect)envelope;
- (void)submittedBuffer:(CVPixelBufferRef)image stamp:(PictureStamp)stamp;
- (PictureStamp)stampForBuffer:(CVPixelBufferRef)image;
- (void)clearSubmissions;
- (void)rememberWindow:(BOOL)right;
- (void)saveWindow;
- (void)invalidateMapping;
- (CALayer *)pictureLayer;
- (BOOL)coverDesktop;
- (void)previewDesktop:(BOOL)preview;
- (void)revealDesktop;
- (void)refresh;
- (void)windowGeometryChanged;
- (void)changeMode:(DisplayMode)mode pan:(NSPoint)pan;
- (void)retireSource;
- (void)setSource:(NSSize)source;
@end

@implementation UnionDisplay
- (BOOL)attach:(UnionProbeWindow *)owner mode:(DisplayMode)mode {
    viewer = owner;
    NSWindow *w = owner.window;
    if (w.delegate && w.delegate != self) return NO;
    w.delegate = self;
    w.collectionBehavior = NSWindowCollectionBehaviorFullScreenPrimary;
    [self configureVideo:owner.layer];
    layout.mode = mode;
    [self refresh];
    return !owner.windowFailure && valid_rect(layout.bounds);
}
- (void)submittedBuffer:(CVPixelBufferRef)image stamp:(PictureStamp)stamp {
    avBuffers[avNext] = (__bridge id)image;
    avStamps[avNext] = stamp;
    avNext = (avNext + 1) % 3;
}
// AVFoundation may report the displayed picture through a new CVPixelBuffer
// over the submitted surface, so object identity alone misses it.
static BOOL same_surface(id submitted, CVPixelBufferRef displayed) {
    IOSurfaceRef ours = submitted ? CVPixelBufferGetIOSurface((__bridge CVPixelBufferRef)submitted) : NULL;
    IOSurfaceRef theirs = CVPixelBufferGetIOSurface(displayed);
    return ours && theirs && IOSurfaceGetID(ours) == IOSurfaceGetID(theirs);
}
- (PictureStamp)stampForBuffer:(CVPixelBufferRef)image {
    // A lagging or unrecognized raster must never borrow a newer deadline.
    if (same_surface(avVisible, image)) return avVisibleStamp;
    for (unsigned n = 0; n < 3; ++n) {
        unsigned i = (avNext + n) % 3;
        if (!same_surface(avBuffers[i], image)) continue;
        avVisible = avBuffers[i];
        avVisibleStamp = avStamps[i];
        return avVisibleStamp;
    }
    return (PictureStamp){0};
}
- (void)clearSubmissions {
    for (unsigned i = 0; i < 3; ++i) avBuffers[i] = nil;
    avVisible = nil;
    avVisibleStamp = (PictureStamp){0};
}
- (void)configureVideo:(AVSampleBufferDisplayLayer *)video {
    video.autoresizingMask = 0;
    video.actions = @{@"position":NSNull.null, @"bounds":NSNull.null, @"videoGravity":NSNull.null,
                      @"contentsScale":NSNull.null, @"opacity":NSNull.null};
}
- (CALayer *)pictureLayer {
    return layout.mode == DisplaySharp ? sharp.surface : viewer.layer;
}
// Only reuse the original placement while the user hasn't moved or resized
// the actual window. AppKit may round our requested frame during placement.
- (NSRect)fittingEnvelope {
    NSRect current = viewer.window.frame;
    return NSEqualRects(current, fittedFrame) ? fitEnvelope : current;
}
- (void)recordEnvelope:(NSRect)envelope {
    fitEnvelope = envelope;
    fittedFrame = viewer.window.frame;
}
- (NSRect)fittedFrameIn:(NSRect)envelope style:(NSWindowStyleMask)style {
    if (!layout.source.width || layout.mode == DisplayPixel) return envelope;
    NSWindow *w = viewer.window;
    CGFloat scale = w.backingScaleFactor;
    NSRect available = [w.class contentRectForFrameRect:envelope styleMask:style];
    if (!valid_rect(available) || !(scale > 0)) return envelope;
    DisplayLayout fit = display_layout(DisplaySharp, available, scale, layout.source, NSZeroPoint);
    NSRect target = [w.class frameRectForContentRect:fit.frame styleMask:style];
    // Align the outside edge to the requested side. On narrow screens keep
    // the vertical centering and remove the unused rows instead.
    target.size.width = MIN(NSWidth(target), NSWidth(envelope));
    target.size.height = MIN(NSHeight(target), NSHeight(envelope));
    target.origin.x = NSMidX(envelope) > NSMidX(w.screen.visibleFrame) ?
        NSMaxX(envelope) - NSWidth(target) : NSMinX(envelope);
    target.origin.y = MAX(NSMinY(envelope), MIN(NSMinY(target), NSMaxY(envelope) - NSHeight(target)));
    NSSize minimum = w.minSize;
    if (NSWidth(target) < minimum.width || NSHeight(target) < minimum.height ||
        NSWidth(target) < [w.class minFrameWidthWithTitle:w.title styleMask:viewer_titled_style]) return envelope;
    return rect_inside(envelope, target) ? target : envelope;
}
- (void)rememberWindow:(BOOL)right { remember = YES; rightHalf = right; }
- (void)snapshotWindow {
    NSWindow *w = viewer.window;
    if (minimized || transitioning || (w.styleMask & NSWindowStyleMaskFullScreen)) return;
    titled = (w.styleMask & NSWindowStyleMaskTitled) != 0;
    NSRect envelope = [self fittingEnvelope];
    fullHeight = fills_height(envelope, w.screen.visibleFrame);
    normalFrame = (fullHeight || titled) ? envelope :
        [w.class frameRectForContentRect:envelope styleMask:viewer_titled_style];
}
- (void)saveWindow {
    if (!remember || viewer.windowFailure) return;
    [self snapshotWindow];
    if (valid_rect(normalFrame)) [NSUserDefaults.standardUserDefaults setObject:@{
        @"frame":NSStringFromRect(normalFrame), @"chrome":@(titled), @"fullHeight":@(fullHeight),
        @"mode":@(layout.mode), @"right":@(rightHalf)
    } forKey:display_defaults];
}
- (void)invalidateMapping { matched = NO; }
- (void)changeMode:(DisplayMode)mode pan:(NSPoint)pan {
    [self invalidateMapping];
    if (layout.mode == DisplaySharp && mode != DisplaySharp && viewer) {
        // A hidden AV renderer can still report the picture it showed before
        // Sharp. Start empty, so returning to Fit cannot revive that picture.
        AVSampleBufferDisplayLayer *next = [AVSampleBufferDisplayLayer new];
        if (!next) { fail_live_window(viewer, WindowPumpFailed); return; }
        [self configureVideo:next];
        next.opacity = 0;
        [viewer.layer removeFromSuperlayer];
        viewer.layer = next;
        [viewer.window.contentView.layer addSublayer:next];
    }
    if (mode == DisplaySharp) [self clearSubmissions];
    if ((layout.mode == DisplayPixel) != (mode == DisplayPixel)) fitPending = YES;
    layout = display_layout(mode, layout.bounds, layout.scale, layout.source, pan);
    dirty = YES;
    [self refresh];
}
// Inside renderer admission: no AppKit, input callbacks or transaction flush.
// An input window keeps its old geometry only for local hit testing while
// blank. No image is matched; the next clean aperture must be checked anew.
- (void)retireSource {
    awaitingSource = YES;
    matched = reattachSharp = NO;
}
- (void)setSource:(NSSize)source {
    BOOL unchanged = awaitingSource && CGSizeEqualToSize(source, layout.source);
    awaitingSource = matched = NO;
    if (unchanged) {
        // Flush detached Sharp's swap chain, but did not change the crop,
        // mode or window. Recreate it on the next AppKit turn.
        reattachSharp = layout.mode == DisplaySharp;
        return;
    }
    layout = display_layout(layout.mode, layout.bounds, layout.scale, source, NSZeroPoint);
    fitPending = source.width > 0;
    dirty = YES;
}
// A sibling, not a child of either replaceable renderer. The cover persists
// as the input fence until the replacement picture is actually observed.
- (BOOL)coverDesktop {
    desktopMask = [CALayer layer];
    desktopNotice = [CATextLayer layer];
    if (!desktopMask || !desktopNotice) return NO;
    desktopMask.actions = @{@"bounds":NSNull.null, @"position":NSNull.null,
                            kCAOnOrderIn:NSNull.null, kCAOnOrderOut:NSNull.null};
    desktopMask.autoresizingMask = kCALayerWidthSizable | kCALayerHeightSizable;
    desktopMask.zPosition = 1; // Also above subsequently attached AV or Sharp layers.
    desktopMask.backgroundColor = NSColor.blackColor.CGColor;
    desktopMask.opaque = YES;
    desktopNotice.actions = @{@"bounds":NSNull.null, @"position":NSNull.null, @"contentsScale":NSNull.null};
    desktopNotice.alignmentMode = kCAAlignmentCenter;
    desktopNotice.wrapped = YES;
    NSFont *font = [NSFont systemFontOfSize:18];
    desktopNotice.font = (__bridge CFTypeRef)font;
    desktopNotice.fontSize = font.pointSize;
    desktopNotice.foregroundColor = NSColor.whiteColor.CGColor;
    desktopNotice.string = @"Windows control paused\nA permission prompt can take a few seconds to appear here.\nIf nothing appears, check the Surface.\nWhen video returns, move or click here. Wait for green.";
    [desktopMask addSublayer:desktopNotice];
    [self refresh];
    return desktopMask.superlayer && desktopNotice.superlayer == desktopMask;
}
// Fully occluded drawables can be dropped, leaving no presentedTime. Move
// only the new swap chain above the mask, never the retired AV layer.
// A replacement surface starts at zero, even during a resize or mode change.
- (void)previewDesktop:(BOOL)preview {
    CALayer *surface = sharp.surface;
    if (!surface) return;
    BOOL eligible = preview && desktopMask && !awaitingSource && !transitioning && !minimized &&
        layout.mode == DisplaySharp && desktopMask.superlayer &&
        surface.superlayer == desktopMask.superlayer;
    CGFloat z = eligible ? desktopMask.zPosition + 1 : 0;
    if (surface.zPosition != z) surface.zPosition = z;
}
- (void)revealDesktop {
    [self previewDesktop:NO];
    [desktopMask removeFromSuperlayer];
    desktopMask = nil;
    desktopNotice = nil;
}
- (void)refresh {
    UnionProbeWindow *owner = viewer;
    if (!owner || owner.windowFailure || owner.changingFrame) return;
    NSWindow *w = owner.window;
    // setSource runs inside renderer admission. Defer window work and
    // coalesce synchronous resize callbacks into this single mapping change.
    if (fitPending && owner.fillsUsableHeight && !transitioning &&
        !(w.styleMask & NSWindowStyleMaskFullScreen)) {
        fitPending = NO;
        owner.changingFrame = YES;
        @try {
            NSRect envelope = [self fittingEnvelope];
            NSRect target = [self fittedFrameIn:envelope style:w.styleMask];
            if (!NSEqualRects(w.frame, target)) {
                [self invalidateMapping];
                [w setFrame:target display:NO];
                [w.contentView layoutSubtreeIfNeeded];
                if (!valid_rect(w.frame) || !valid_rect(w.contentView.bounds)) {
                    fail_live_window(owner, PictureFitFailed);
                    return;
                }
            }
            [self recordEnvelope:envelope];
        } @catch (NSException *exception) {
            (void)exception;
            fail_live_window(owner, PictureFitFailed);
            return;
        } @finally { owner.changingFrame = NO; }
    }
    NSView *v = w.contentView;
    NSRect bounds = v.bounds;
    CGFloat scale = w.backingScaleFactor;
    if (!valid_rect(bounds) || !(scale > 0)) { [self invalidateMapping]; return; }
    if (desktopMask) {
        CALayer *backing = v.layer;
        if (desktopMask.superlayer != backing) [backing addSublayer:desktopMask];
        if (!NSEqualRects(desktopMask.frame, bounds)) desktopMask.frame = bounds;
        if (desktopNotice.contentsScale != scale) desktopNotice.contentsScale = scale;
        CGFloat width = MAX(0, NSWidth(bounds) - 16);
        NSRect lines = [desktopNotice.string boundingRectWithSize:NSMakeSize(width, CGFLOAT_MAX)
            options:NSStringDrawingUsesLineFragmentOrigin
            attributes:@{NSFontAttributeName:(__bridge NSFont *)desktopNotice.font} context:nil];
        // CATextLayer's lines are about 1% taller, and it drops one that does not fit.
        CGFloat height = MIN(NSHeight(bounds), ceil(NSHeight(lines) * 1.02));
        NSRect text = NSMakeRect(8, (NSHeight(bounds) - height) / 2, width, height);
        if (!NSEqualRects(desktopNotice.frame, text)) desktopNotice.frame = text;
    }
    if (!NSEqualRects(bounds, layout.bounds) || layout.scale != scale) {
        [self invalidateMapping];
        layout = display_layout(layout.mode, bounds, scale, layout.source, layout.pan);
        dirty = YES;
    }
    if (layout.mode != DisplaySharp && sharp) {
        if (sharp.surface) [sharp detach];
        [sharp discardUntil:DISPATCH_TIME_NOW];
    }
    if (!dirty && !reattachSharp) {
        // A queued sample for a previous mode can arrive even after we
        // observed a matching one. Hide it until the next matching raster.
        float opacity = matched && layout.mode != DisplaySharp ? 1 : 0;
        if (owner.layer.opacity != opacity) owner.layer.opacity = opacity;
        return;
    }
    // A source replacement may already have been observed before this AppKit
    // turn. A real mapping change always wins over a same-size reattachment.
    BOOL remap = dirty;
    dirty = reattachSharp = NO;
    if (remap) [self invalidateMapping];
    v.layer.masksToBounds = YES;
    AVSampleBufferDisplayLayer *video = owner.layer;
    if (layout.mode == DisplaySharp) {
        video.opacity = 0;
        if (!layout.source.width || awaitingSource) { [sharp detach]; return; }
        if (!sharp) {
            sharp = [UnionSharpQueue new];
            [sharp prepare];
        }
        if (![sharp attach:v.layer layout:layout]) fail_live_window(owner, SharpAttachmentFailed);
        return;
    }
    video.contentsScale = scale;
    video.videoGravity = layout.mode == DisplayFit ? AVLayerVideoGravityResizeAspect : AVLayerVideoGravityResize;
    video.frame = layout.frame;
}
- (void)windowGeometryChanged {
    [self invalidateMapping];
    dirty = YES;
    [self refresh];
}
- (void)windowWillMiniaturize:(NSNotification *)note {
    (void)note;
    if (remember) [self snapshotWindow];
    minimized = YES;
    if (desktopMask) [self previewDesktop:NO];
    [self invalidateMapping];
}
- (void)windowDidDeminiaturize:(NSNotification *)note {
    (void)note;
    minimized = NO;
    [self windowGeometryChanged];
}
- (void)windowWillClose:(NSNotification *)note {
    (void)note;
    viewer.closeRequested = YES;
    [self invalidateMapping];
}
- (void)windowDidResize:(NSNotification *)note { (void)note; [self windowGeometryChanged]; }
- (void)windowDidEndLiveResize:(NSNotification *)note {
    (void)note;
    fitPending = layout.mode != DisplayPixel;
    [self windowGeometryChanged];
}
- (void)windowDidChangeScreen:(NSNotification *)note { (void)note; [self windowGeometryChanged]; }
- (void)windowDidChangeBackingProperties:(NSNotification *)note { (void)note; [self windowGeometryChanged]; }
- (void)windowWillEnterFullScreen:(NSNotification *)note {
    (void)note;
    if (remember) [self snapshotWindow];
    transitioning = YES;
    [self invalidateMapping];
}
- (void)windowWillExitFullScreen:(NSNotification *)note { (void)note; transitioning = YES; [self invalidateMapping]; }
- (void)finishTransition { transitioning = NO; [self windowGeometryChanged]; }
- (void)windowDidEnterFullScreen:(NSNotification *)note { (void)note; [self finishTransition]; }
- (void)windowDidExitFullScreen:(NSNotification *)note { (void)note; [self finishTransition]; }
- (void)windowDidFailToEnterFullScreen:(NSWindow *)w { (void)w; [self finishTransition]; }
- (void)windowDidFailToExitFullScreen:(NSWindow *)w { (void)w; [self finishTransition]; }

- (NSMenu *)installInMenu:(NSMenu *)main {
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Display"];
    menu.delegate = self;
    menu.autoenablesItems = NO;
    NSArray *modes = @[@"Fit", @"Pixel Perfect", @"Sharper Fit"];
    // Let users switch without entering AppKit's nested menu tracking loop.
    NSArray *shortcuts = @[@"1", @"2", @"3"];
    for (NSInteger i = DisplayFit; i <= DisplaySharp; ++i) {
        NSMenuItem *item = [menu addItemWithTitle:modes[i] action:@selector(displayAction:) keyEquivalent:shortcuts[i]];
        item.keyEquivalentModifierMask = NSEventModifierFlagCommand;
        item.target = self;
        item.tag = i;
    }
    [menu addItem:NSMenuItem.separatorItem];
    NSArray *directions = @[@"Pan Left", @"Pan Right", @"Pan Up", @"Pan Down", @"Center Image"];
    unichar keys[] = {NSLeftArrowFunctionKey, NSRightArrowFunctionKey, NSUpArrowFunctionKey, NSDownArrowFunctionKey};
    for (NSInteger i = PanLeft; i <= PanCenter; ++i) {
        NSString *key = i == PanCenter ? @"" : [NSString stringWithCharacters:&keys[i - PanLeft] length:1];
        NSMenuItem *item = [menu addItemWithTitle:directions[i - PanLeft] action:@selector(displayAction:) keyEquivalent:key];
        item.target = self;
        item.tag = i;
        item.keyEquivalentModifierMask = NSEventModifierFlagCommand;
    }
    [menu addItem:NSMenuItem.separatorItem];
    NSMenuItem *full = [menu addItemWithTitle:@"Enter Full Screen" action:@selector(displayAction:) keyEquivalent:@"f"];
    full.target = self;
    full.tag = FullScreen;
    full.keyEquivalentModifierMask = NSEventModifierFlagCommand | NSEventModifierFlagControl;
    [menu addItem:NSMenuItem.separatorItem];
    for (NSInteger i = Geometry; i <= Magnification; ++i) {
        NSMenuItem *item = [menu addItemWithTitle:@"" action:NULL keyEquivalent:@""];
        item.tag = i;
        item.enabled = NO;
    }
    [main addItemWithTitle:@"Display" action:NULL keyEquivalent:@""].submenu = menu;
    return menu;
}
- (void)menuNeedsUpdate:(NSMenu *)menu {
    [self refresh];
    for (NSInteger i = DisplayFit; i <= DisplaySharp; ++i)
        [menu itemWithTag:i].state = layout.mode == i ? NSControlStateValueOn : NSControlStateValueOff;
    BOOL pixel = layout.mode == DisplayPixel;
    NSRect image = layout.image;
    CGFloat w = round(NSWidth(layout.bounds) * layout.scale), h = round(NSHeight(layout.bounds) * layout.scale);
    [menu itemWithTag:PanLeft].enabled = pixel && NSMinX(image) < 0;
    [menu itemWithTag:PanRight].enabled = pixel && NSMaxX(image) > w;
    [menu itemWithTag:PanUp].enabled = pixel && NSMinY(image) < 0;
    [menu itemWithTag:PanDown].enabled = pixel && NSMaxY(image) > h;
    [menu itemWithTag:PanCenter].enabled = pixel && !NSEqualPoints(layout.pan, NSZeroPoint);
    [menu itemWithTag:FullScreen].title = (viewer.window.styleMask & NSWindowStyleMaskFullScreen) ?
        @"Exit Full Screen" : @"Enter Full Screen";
    [menu itemWithTag:FullScreen].enabled = !transitioning;
    [menu itemWithTag:Geometry].title = [NSString stringWithFormat:@"Window %.0f × %.0f px  ·  %.1f× backing", w, h, layout.scale];
    [menu itemWithTag:Magnification].title = matched ? [NSString stringWithFormat:
        @"Source %.0f × %.0f  →  %.0f × %.0f px  (%.1f%%)", layout.source.width, layout.source.height,
        NSWidth(image), NSHeight(image), 100 * NSWidth(image) / layout.source.width] : @"Waiting for video";
}
- (void)displayAction:(NSMenuItem *)item {
    UnionProbeWindow *owner = viewer;
    if (!owner.liveMenu || owner.windowFailure || transitioning) return;
    @try {
        if (item.tag == FullScreen) {
            [self invalidateMapping];
            [owner.window toggleFullScreen:item];
        } else if (item.tag >= DisplayFit && item.tag <= DisplaySharp) {
            [self changeMode:item.tag pan:NSZeroPoint];
        } else if (layout.mode == DisplayPixel) {
            NSPoint pan = layout.pan;
            // Keep overlap between steps even in a small window.
            CGFloat dx = MAX(1, floor(NSWidth(layout.bounds) * layout.scale / 4));
            CGFloat dy = MAX(1, floor(NSHeight(layout.bounds) * layout.scale / 4));
            switch (item.tag) {
                case PanLeft: pan.x -= dx; break;
                case PanRight: pan.x += dx; break;
                case PanUp: pan.y -= dy; break;
                case PanDown: pan.y += dy; break;
                case PanCenter: pan = NSZeroPoint; break;
                default: return;
            }
            [self changeMode:DisplayPixel pan:pan];
        }
    } @catch (NSException *exception) { (void)exception; fail_live_window(owner, WindowPumpFailed); }
}
@end
