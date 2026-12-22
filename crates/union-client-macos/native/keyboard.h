// AppKit client for the viewer's already-dequeued events. Only routeKey:
// drives interpretation; ordinary responder dispatch never submits input.
#import <AppKit/AppKit.h>
#import <Carbon/Carbon.h>
#import <IOKit/hidsystem/IOLLEvent.h>
#include <string.h>

// Array order is the side-bit order of interaction::Modifiers.
static const struct {
    uint16_t code;
    NSEventModifierFlags side, group;
} union_key_sides[] = {
    {kVK_Shift,        NX_DEVICELSHIFTKEYMASK, NSEventModifierFlagShift},
    {kVK_RightShift,   NX_DEVICERSHIFTKEYMASK, NSEventModifierFlagShift},
    {kVK_Control,      NX_DEVICELCTLKEYMASK,   NSEventModifierFlagControl},
    {kVK_RightControl, NX_DEVICERCTLKEYMASK,   NSEventModifierFlagControl},
    {kVK_Option,       NX_DEVICELALTKEYMASK,   NSEventModifierFlagOption},
    {kVK_RightOption,  NX_DEVICERALTKEYMASK,   NSEventModifierFlagOption},
};
enum { UnionSideCount = sizeof(union_key_sides) / sizeof(union_key_sides[0]), UnionUnsupported = 64 };

static BOOL union_navigation_key(uint16_t code) {
    switch (code) {
        case kVK_Home: case kVK_End: case kVK_PageUp: case kVK_PageDown: case kVK_ForwardDelete:
        case kVK_LeftArrow: case kVK_RightArrow: case kVK_UpArrow: case kVK_DownArrow: return YES;
        default: return NO;
    }
}

static uint8_t union_key_modifiers(NSEvent *event) {
    NSEventModifierFlags flags = event.modifierFlags & ~NX_NONCOALSESCEDMASK;
    // AppKit also labels navigation keys as function/numeric-pad keys.
    // A physical Fn transition is not a navigation event and always vetoes.
    if ((event.type == NSEventTypeKeyDown || event.type == NSEventTypeKeyUp) && union_navigation_key(event.keyCode))
        flags &= ~(NSEventModifierFlagNumericPad | NSEventModifierFlagFunction);
    NSEventModifierFlags expected = 0;
    uint8_t sides = 0;
    for (unsigned i = 0; i < UnionSideCount; ++i) {
        if (flags & union_key_sides[i].side) {
            sides |= 1u << i;
            expected |= union_key_sides[i].side | union_key_sides[i].group;
        }
    }
    return flags == expected ? sides : sides | UnionUnsupported;
}

enum { UnionKeyDown = 1, UnionKeyUp, UnionKeyRepeat, UnionCommit, UnionKeyVeto };
enum { UnionKeyNone, UnionPhysicalKey, UnionTextKey };

// One interpretation may contain several inserts. Validate the entire result
// before emitting a prefix. The receiver queue holds at most 64 transitions.
typedef struct {
    uint32_t scalars[64];
    NSUInteger count;
    BOOL invalid, sealed;
} UnionInterpretation;

@interface UnionKeyboardView : NSView <NSTextInputClient> {
    uint8_t _held[128], _modifiers;
    NSString *_marked;
    NSRange _selection;
    BOOL _usedContext;
    UnionInterpretation *_current;
}
@property(nonatomic) BOOL acceptingKeys;
@property(nonatomic, copy) BOOL (^keySink)(uint32_t kind, uint16_t code, uint8_t modifiers, uint32_t scalar);
- (BOOL)routeKey:(NSEvent *)event;
- (BOOL)idleForHover;
- (void)cancelKeys;
@end

@implementation UnionKeyboardView
- (BOOL)acceptsFirstResponder { return YES; }

- (void)clearComposition {
    _marked = nil;
    _selection = NSMakeRange(0, 0);
}

- (BOOL)idleForHover {
    if (_current || _marked || _modifiers) return NO;
    for (size_t i = 0; i < sizeof(_held); ++i)
        if (_held[i] != UnionKeyNone) return NO;
    return YES;
}

- (void)cancelKeys {
    _acceptingKeys = NO;
    _current = NULL;
    memset(_held, 0, sizeof(_held));
    _modifiers = 0;
    [self clearComposition];
    // Even a dead key without a visible mark can leave conversion state.
    // Reentrant callbacks from discard cannot reach the borrowed sink.
    if (_usedContext) {
        _usedContext = NO;
        [self.inputContext discardMarkedText];
    }
}

- (void)vetoKeys {
    if (_acceptingKeys && _keySink) _keySink(UnionKeyVeto, 0, 0, 0);
    if (_acceptingKeys) [self cancelKeys];
}

- (void)interpretViewerKey:(NSEvent *)event {
    UnionInterpretation result = {0};
    _usedContext = YES;
    _current = &result;
    @try {
        [self interpretKeyEvents:@[event]];
        if (_current != &result) return; // cancelled, even if already reauthorized
        result.sealed = YES; // no further callbacks, including during sink delivery
        if (result.invalid) {
            [self vetoKeys];
            return;
        }
        for (NSUInteger i = 0; i < result.count; ++i) {
            if (!_acceptingKeys || !_keySink || !_keySink(UnionCommit, 0, _modifiers, result.scalars[i])) {
                [self cancelKeys];
                break;
            }
            if (_current != &result) break;
        }
    } @finally {
        _current = NULL;
    }
}

- (BOOL)routeKey:(NSEvent *)event {
    if (!_acceptingKeys || !_keySink) return NO;
    NSEventType type = event.type;
    uint16_t code = event.keyCode;
    NSEventModifierFlags flags = event.modifierFlags;
    if ((flags & (NSEventModifierFlagCommand | NX_DEVICELCMDKEYMASK | NX_DEVICERCMDKEYMASK)) ||
        code == kVK_Command || code == kVK_RightCommand) {
        [self vetoKeys];
        return NO; // let AppKit handle system and menu shortcuts
    }
    if (code == kVK_Escape && (flags & NSEventModifierFlagControl) && (flags & NSEventModifierFlagOption)) {
        [self vetoKeys];
        return YES;
    }
    uint8_t mods = union_key_modifiers(event);
    if (_current || (mods & UnionUnsupported) || code >= sizeof(_held)) {
        [self vetoKeys];
        return NO;
    }
    BOOL down = type == NSEventTypeKeyDown;
    BOOL repeat = down && event.isARepeat;
    uint8_t side = 0;
    if (type == NSEventTypeFlagsChanged) {
        for (unsigned i = 0; i < UnionSideCount; ++i)
            if (code == union_key_sides[i].code) side = 1u << i;
        if (!side) {
            [self vetoKeys];
            return NO;
        }
        down = (mods & side) != 0;
    }
    if ((mods & ~side) != (_modifiers & ~side)) {
        [self vetoKeys];
        return NO;
    }
    // Hold the original decision through repeat/up, even when the modifiers
    // have changed. Neither stale edge can seed a new interpretation.
    uint8_t route = _held[code];
    if (!down || repeat) {
        if (route == UnionKeyNone) return YES;
        if (!down) _held[code] = UnionKeyNone;
    } else {
        BOOL printable = code < kVK_Delete && code != kVK_Return && code != kVK_Tab && code != kVK_ISO_Section;
        BOOL control = code == kVK_Return || code == kVK_Tab || code == kVK_Delete || code == kVK_Escape ||
                       union_navigation_key(code);
        if (route != UnionKeyNone || !(side || printable || control)) {
            [self vetoKeys];
            return NO;
        }
        // Option can start a dead key. While composing, Return, arrows, etc.
        // belong to the input method, not to the remote physical keyboard.
        route = !side && !(flags & NSEventModifierFlagControl) && (printable || self.hasMarkedText)
                ? UnionTextKey : UnionPhysicalKey;
        _held[code] = route;
    }
    _modifiers = mods;
    if (route == UnionTextKey) {
        if (down && !(flags & NSEventModifierFlagControl)) [self interpretViewerKey:event];
    } else {
        uint32_t kind = repeat ? UnionKeyRepeat : down ? UnionKeyDown : UnionKeyUp;
        if (!_keySink(kind, code, mods, 0)) [self cancelKeys];
    }
    return YES;
}

// The only editable document is the current local conversion. Never fetch
// surrounding text or honor replacement of an earlier, already sent commit.
- (NSString *)viewerString:(id)value replacing:(NSRange)range {
    if (!_current || _current->sealed || _current->invalid || !_acceptingKeys || !_keySink) return nil;
    NSString *text = [value isKindOfClass:NSAttributedString.class] ? [value string] : value;
    if (![text isKindOfClass:NSString.class] || text.length > 128 ||
        (range.location != NSNotFound && !NSEqualRanges(range, NSMakeRange(0, _marked.length)))) {
        _current->invalid = YES;
        return nil;
    }
    return text;
}

- (void)insertText:(id)value { [self insertText:value replacementRange:NSMakeRange(NSNotFound, 0)]; }

- (void)insertText:(id)value replacementRange:(NSRange)range {
    NSString *text = [self viewerString:value replacing:range];
    if (!text) return;
    [self clearComposition];
    NSUInteger length = text.length;
    for (NSUInteger i = 0; i < length; ++i) {
        unichar unit = [text characterAtIndex:i];
        uint32_t scalar = unit;
        if (CFStringIsSurrogateHighCharacter(unit) && i + 1 < length &&
            CFStringIsSurrogateLowCharacter([text characterAtIndex:i + 1])) {
            scalar = CFStringGetLongCharacterForSurrogatePair(unit, [text characterAtIndex:++i]);
        } else if (CFStringIsSurrogateHighCharacter(unit) || CFStringIsSurrogateLowCharacter(unit)) {
            _current->invalid = YES;
            return;
        }
        if (_current->count == 64 || scalar < 0x20 || (scalar >= 0x7f && scalar <= 0x9f)) {
            _current->invalid = YES;
            return;
        }
        _current->scalars[_current->count++] = scalar;
    }
}

- (void)doCommandBySelector:(SEL)selector {
    if (!_current || _current->sealed) return;
    if (selector == @selector(cancelOperation:)) [self clearComposition];
    else _current->invalid = YES; // no arbitrary actions or guessed text
}

- (void)setMarkedText:(id)value selectedRange:(NSRange)selection replacementRange:(NSRange)range {
    NSString *text = [self viewerString:value replacing:range];
    if (!text) return;
    if (selection.location > text.length || selection.length > text.length - selection.location) {
        _current->invalid = YES;
        return;
    }
    _marked = text.length ? [text copy] : nil;
    _selection = selection;
}

- (void)unmarkText {
    // Unmark leaves the text in the document. Only the interpretation which
    // owns this callback can turn it into a commit; cancellation never can.
    NSString *text = _marked;
    [self clearComposition];
    if (text) [self insertText:text];
}
- (NSRange)selectedRange { return _selection; }
- (NSRange)markedRange { return NSMakeRange(_marked ? 0 : NSNotFound, _marked.length); }
- (BOOL)hasMarkedText { return _marked != nil; }
- (NSArray<NSAttributedStringKey> *)validAttributesForMarkedText { return @[]; }

- (NSAttributedString *)attributedSubstringForProposedRange:(NSRange)range actualRange:(NSRangePointer)actual {
    if (range.location >= _marked.length) return nil;
    range.length = MIN(range.length, _marked.length - range.location);
    if (actual) *actual = range;
    return [[NSAttributedString alloc] initWithString:[_marked substringWithRange:range]];
}

- (NSRect)firstRectForCharacterRange:(NSRange)range actualRange:(NSRangePointer)actual {
    // No remote caret is available. Anchor the candidate panel at the bottom
    // center of the viewer, converting the current geometry to screen points.
    if (actual) *actual = NSMakeRange(MIN(range.location, _marked.length), 0);
    NSRect bounds = self.bounds;
    NSRect anchor = NSMakeRect(NSMidX(bounds), NSMinY(bounds), 1, 16);
    return [self.window convertRectToScreen:[self convertRect:anchor toView:nil]];
}

- (NSUInteger)characterIndexForPoint:(NSPoint)point { (void)point; return NSNotFound; }
@end
