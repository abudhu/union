// No NSApplication, NSWindow, keyboard source or input method. Deliver only
// the callbacks that a synchronous AppKit interpretation would make.
@interface UnionTestKey : NSObject
@property NSEventType type;
@property unsigned short keyCode;
@property NSEventModifierFlags modifierFlags;
@property(getter=isARepeat) BOOL repeat;
@end
@implementation UnionTestKey
@end

static NSEvent *test_key(NSEventType type, uint16_t code, NSEventModifierFlags flags, BOOL repeat) {
    UnionTestKey *event = [UnionTestKey new];
    event.type = type;
    event.keyCode = code;
    event.modifierFlags = flags;
    event.repeat = repeat;
    return (id)event;
}

@interface UnionTestKeyboard : UnionKeyboardView
@property(copy) void (^interpret)(UnionTestKeyboard *client);
@property unsigned discards;
@end
@implementation UnionTestKeyboard
- (void)interpretKeyEvents:(NSArray<NSEvent *> *)events {
    check(events.count == 1 && events.firstObject.type == NSEventTypeKeyDown,
          "interpret only the current key down");
    self.interpret(self);
}
- (NSTextInputContext *)inputContext { return (id)self; }
- (void)discardMarkedText {
    ++self.discards;
    [self insertText:@"late" replacementRange:NSMakeRange(NSNotFound, 0)];
}
@end

static void test_union_keyboard(void) {
    const NSEventModifierFlags shift = NSEventModifierFlagShift | NX_DEVICERSHIFTKEYMASK;
    const NSEventModifierFlags control = NSEventModifierFlagControl | NX_DEVICERCTLKEYMASK;
    const NSEventModifierFlags option = NSEventModifierFlagOption | NX_DEVICELALTKEYMASK;
    const NSEventModifierFlags all = shift | control | option | NX_DEVICELSHIFTKEYMASK |
        NX_DEVICELCTLKEYMASK | NX_DEVICERALTKEYMASK;
    check(union_key_modifiers(test_key(NSEventTypeMouseMoved, 0, all | NX_NONCOALSESCEDMASK, NO)) == 63,
          "pointer and keyboard share exact low side bits, not event coalescing metadata");
    for (NSNumber *bad in @[@(NX_DEVICELALTKEYMASK), @(NSEventModifierFlagControl),
                            @(NSEventModifierFlagCapsLock), @(1UL << 30)]) {
        check(union_key_modifiers(test_key(NSEventTypeMouseMoved, 0, bad.unsignedIntegerValue, NO)) & 64,
              "ambiguous or unsupported modifier state cannot become clean input");
    }

    UnionTestKeyboard *view = [UnionTestKeyboard new];
    __block unsigned calls = 0;
    __block struct { uint32_t kind, scalar; uint16_t code; uint8_t mods; } last = {0};
    __block BOOL allow = YES;
    __block BOOL late = NO;
    __weak UnionTestKeyboard *weakView = view;
    view.keySink = ^BOOL(uint32_t kind, uint16_t code, uint8_t mods, uint32_t scalar) {
        ++calls;
        last = (typeof(last)){kind, scalar, code, mods};
        if (late) {
            late = NO;
            [weakView insertText:@"late"];
        }
        return allow;
    };
    const NSRange implicit = NSMakeRange(NSNotFound, 0);
    NSEvent *letter = test_key(NSEventTypeKeyDown, kVK_ANSI_E, 0, NO);
    NSEvent *letterUp = test_key(NSEventTypeKeyUp, kVK_ANSI_E, 0, NO);
    check(![view routeKey:letter] && !calls, "inactive view leaves the local key alone");
    view.acceptingKeys = YES;
    [view routeKey:test_key(NSEventTypeFlagsChanged, kVK_Option, option, NO)];
    check(calls == 1 && last.kind == 1 && last.code == kVK_Option && last.mods == 16,
          "Option side has a real physical down");
    view.interpret = ^(UnionTestKeyboard *client) {
        [client setMarkedText:@"´" selectedRange:NSMakeRange(1, 0) replacementRange:implicit];
    };
    check([view routeKey:test_key(NSEventTypeKeyDown, kVK_ANSI_E, option, NO)] &&
          [view routeKey:test_key(NSEventTypeKeyUp, kVK_ANSI_E, option, NO)] && calls == 1,
          "Option dead key makes no physical or committed letter");
    NSRange actual;
    NSAttributedString *marked = [view attributedSubstringForProposedRange:NSMakeRange(0, 8) actualRange:&actual];
    check(view.hasMarkedText && NSEqualRanges(actual, view.markedRange) && [marked.string isEqual:@"´"] &&
          NSEqualRanges(view.selectedRange, NSMakeRange(1, 0)), "IME can query bounded marked text and selection");
    [view routeKey:test_key(NSEventTypeFlagsChanged, kVK_Option, 0, NO)];
    check(calls == 2 && last.kind == 2 && !last.mods, "Option release leaves composition intact");
    view.interpret = ^(UnionTestKeyboard *client) {
        [client insertText:[[NSAttributedString alloc] initWithString:@"é"] replacementRange:client.markedRange];
    };
    check([view routeKey:letter] && [view routeKey:letterUp] && !view.hasMarkedText && calls == 3 &&
          last.kind == 4 && last.scalar == 0xe9, "forward the committed scalar once without a physical key pair");

    calls = 0;
    [view routeKey:test_key(NSEventTypeFlagsChanged, kVK_RightShift, shift, NO)];
    view.interpret = ^(UnionTestKeyboard *client) { [client insertText:@"A\U0001D11E"]; };
    [view routeKey:test_key(NSEventTypeKeyDown, kVK_ANSI_A, shift, NO)];
    check(calls == 3 && last.kind == 4 && last.scalar == 0x1d11e && last.mods == 2,
          "Shift text includes one Unicode scalar for a complete surrogate pair");
    [view cancelKeys];
    view.acceptingKeys = YES;
    [view insertText:@"late" replacementRange:implicit];
    [view setMarkedText:@"late" selectedRange:NSMakeRange(0, 0) replacementRange:implicit];
    [view routeKey:test_key(NSEventTypeKeyDown, kVK_ANSI_A, 0, YES)];
    [view routeKey:test_key(NSEventTypeKeyUp, kVK_ANSI_A, 0, NO)];
    check(!view.hasMarkedText && calls == 3, "a fresh grant cannot inherit text, repeat, or release callbacks");

    calls = 0;
    [view routeKey:test_key(NSEventTypeFlagsChanged, kVK_RightControl, control, NO)];
    [view routeKey:test_key(NSEventTypeKeyDown, kVK_ANSI_E, control, NO)];
    check(calls == 2 && last.kind == 1 && last.code == kVK_ANSI_E && last.mods == 8,
          "Control shortcut stays physical despite a printable key position");
    [view routeKey:test_key(NSEventTypeKeyDown, kVK_ANSI_E, control, YES)];
    check(calls == 3 && last.kind == 3, "physical repeat is never a new down");
    [view routeKey:test_key(NSEventTypeFlagsChanged, kVK_RightControl, 0, NO)];
    [view routeKey:letterUp];
    check(calls == 5 && last.kind == 2 && last.code == kVK_ANSI_E && !last.mods,
          "releasing Control first does not lose the shortcut's physical up");

    calls = 0;
    [view routeKey:test_key(NSEventTypeFlagsChanged, kVK_RightControl, control, NO)];
    check([view routeKey:test_key(NSEventTypeKeyDown, kVK_Escape, control, NO)] &&
          calls == 2 && last.kind == 1 && last.code == kVK_Escape && last.mods == 8 && view.acceptingKeys,
          "Control-Escape reaches Windows as its Start shortcut, unlike the local pause chord");
    [view routeKey:test_key(NSEventTypeKeyUp, kVK_Escape, control, NO)];
    [view routeKey:test_key(NSEventTypeFlagsChanged, kVK_RightControl, 0, NO)];
    check(calls == 4 && last.kind == 2 && [view idleForHover], "the shortcut leaves no local key behind");

    calls = 0;
    [view routeKey:test_key(NSEventTypeKeyDown, kVK_Delete, 0, NO)];
    check(calls == 1 && last.kind == 1 && last.code == kVK_Delete, "ordinary Backspace is physical");
    check(![view routeKey:test_key(NSEventTypeKeyDown, kVK_ANSI_W, NSEventModifierFlagCommand, NO)] &&
          calls == 2 && last.kind == 5, "Command-W both vetoes and reaches the ordinary local menu");
    view.acceptingKeys = YES;
    [view routeKey:test_key(NSEventTypeKeyDown, kVK_Delete, 0, YES)];
    [view routeKey:test_key(NSEventTypeKeyUp, kVK_Delete, 0, NO)];
    check(calls == 2, "revoked physical keys cannot cross into a fresh grant");

    calls = 0;
    [view routeKey:test_key(NSEventTypeFlagsChanged, kVK_RightControl, control, NO)];
    [view routeKey:test_key(NSEventTypeFlagsChanged, kVK_Option, control | option, NO)];
    check([view routeKey:test_key(NSEventTypeKeyDown, kVK_Escape, control | option, NO)] &&
          calls == 3 && last.kind == 5, "pause preempts interpretation and remote Escape");

    calls = 0;
    view.acceptingKeys = YES;
    unsigned before = view.discards;
    view.interpret = ^(UnionTestKeyboard *client) {
        [client setMarkedText:@"x" selectedRange:NSMakeRange(1, 0) replacementRange:implicit];
        [client cancelKeys];
        client.acceptingKeys = YES;
        [client insertText:@"late" replacementRange:implicit];
    };
    [view routeKey:letter];
    check(!view.hasMarkedText && view.discards > before && calls == 0,
          "loss in interpretation discards native conversion and rejects callbacks even after reentry");
    view.interpret = ^(UnionTestKeyboard *client) {
        [client insertText:[@"" stringByPaddingToLength:65 withString:@"x" startingAtIndex:0]];
    };
    [view routeKey:letter];
    check(calls == 1 && last.kind == 5, "overlong commits cannot leak a partial prefix");
    view.acceptingKeys = YES;
    allow = NO;
    view.interpret = ^(UnionTestKeyboard *client) { [client insertText:@"abc"]; };
    [view routeKey:letter];
    check(calls == 2 && last.kind == 4 && last.scalar == 'a', "stop on the first rejected scalar");

    calls = 0;
    view.acceptingKeys = YES;
    allow = YES;
    late = YES;
    [view routeKey:letter];
    check(calls == 3 && last.kind == 4 && last.scalar == 'c',
          "delivery itself is outside interpretation; a nested commit cannot append text");
    [view routeKey:letterUp];

    calls = 0;
    [view routeKey:test_key(NSEventTypeKeyDown, kVK_LeftArrow,
                            NSEventModifierFlagFunction | NSEventModifierFlagNumericPad, NO)];
    check(calls == 1 && last.kind == 1 && last.code == kVK_LeftArrow && !last.mods,
          "navigation metadata does not masquerade as a held modifier");
    [view routeKey:test_key(NSEventTypeFlagsChanged, kVK_Function, NSEventModifierFlagFunction, NO)];
    check(calls == 2 && last.kind == 5, "a physical Fn change remains unsupported");

    calls = 0;
    view.acceptingKeys = YES;
    view.interpret = ^(UnionTestKeyboard *client) {
        [client insertText:@"x"];
        [client insertText:@"\t"];
    };
    [view routeKey:letter];
    check(calls == 1 && last.kind == 5, "invalid later insertion vetoes the entire interpretation");
    view.acceptingKeys = YES;
    view.interpret = ^(UnionTestKeyboard *client) {
        [client setMarkedText:@"k" selectedRange:NSMakeRange(1, 0) replacementRange:implicit];
    };
    [view routeKey:letter];
    [view routeKey:letterUp];
    view.interpret = ^(UnionTestKeyboard *client) { [client insertText:@"字"]; };
    [view routeKey:test_key(NSEventTypeKeyDown, kVK_Return, 0, NO)];
    [view routeKey:test_key(NSEventTypeKeyUp, kVK_Return, 0, NO)];
    check(calls == 2 && last.kind == 4 && last.scalar == 0x5b57 && !view.hasMarkedText,
          "Return accepts the IME candidate without a second physical Return");
    calls = 0;
    view.interpret = ^(UnionTestKeyboard *client) {
        [client setMarkedText:@"字" selectedRange:NSMakeRange(1, 0) replacementRange:implicit];
        [client unmarkText];
        [client unmarkText];
    };
    [view routeKey:letter];
    [view routeKey:letterUp];
    check(calls == 1 && last.kind == 4 && last.scalar == 0x5b57 && !view.hasMarkedText,
          "unmark-only commitment delivers exactly one copy");
    view.interpret = ^(UnionTestKeyboard *client) {
        [client setMarkedText:@"字" selectedRange:NSMakeRange(1, 0) replacementRange:implicit];
        [client doCommandBySelector:@selector(cancelOperation:)];
        [client unmarkText];
    };
    [view routeKey:letter];
    check(calls == 1 && !view.hasMarkedText, "cancelled composition never commits");
    [view cancelKeys];
}
