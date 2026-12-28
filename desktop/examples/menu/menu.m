#import <AppKit/AppKit.h>
#include <stdbool.h>

extern void preview_render(void *context, void *view);
extern bool preview_activate(void *context, int action);
void preview_run(void *context, const char *icon_path);
void preview_row(void *view, int kind, const char *title, const char *detail, int value, bool paused, int action);

enum { KindHeader, KindConnected, KindActive, KindTransfer, KindText, KindItem, KindMore,
       KindCheck, KindDestructive, KindDisabled, KindSeparator, KindReconnect };
static const CGFloat Width = 306, Inset = 16, RowHeight = 32;

static NSString *String(const char *text) {
    return text ? ([NSString stringWithUTF8String:text] ?: @"") : @"";
}

static NSTextField *Label(NSString *text, NSFont *font, NSColor *color) {
    NSTextField *label = [NSTextField labelWithString:text];
    label.font = font;
    label.textColor = color;
    label.lineBreakMode = NSLineBreakByTruncatingTail;
    return label;
}

static NSTextField *Paragraph(NSString *text, NSFont *font, NSColor *color) {
    NSTextField *label = [NSTextField wrappingLabelWithString:text];
    label.font = font;
    label.textColor = color;
    label.selectable = NO;
    label.preferredMaxLayoutWidth = Width - 2 * Inset;
    return label;
}

static NSImage *Symbol(NSString *name) {
    NSImageSymbolConfiguration *style =
        [NSImageSymbolConfiguration configurationWithPointSize:11 weight:NSFontWeightSemibold];
    return [[NSImage imageWithSystemSymbolName:name accessibilityDescription:nil]
        imageWithSymbolConfiguration:style];
}

static NSImageView *Icon(NSImage *image, NSString *accessibilityLabel) {
    NSImageView *view = [NSImageView imageViewWithImage:image];
    view.contentTintColor = NSColor.secondaryLabelColor;
    view.accessibilityLabel = accessibilityLabel;
    view.accessibilityElement = accessibilityLabel != nil;
    return view;
}

static NSImage *Dot(BOOL halo) {
    return [NSImage imageWithSize:NSMakeSize(14, 14) flipped:NO drawingHandler:^BOOL(NSRect rect) {
        if (halo) {
            [[NSColor.systemGreenColor colorWithAlphaComponent:0.25] setFill];
            [[NSBezierPath bezierPathWithOvalInRect:rect] fill];
        }
        [NSColor.systemGreenColor setFill];
        [[NSBezierPath bezierPathWithOvalInRect:NSInsetRect(rect, 3.5, 3.5)] fill];
        return YES;
    }];
}

static void Pin(NSView *child, NSView *parent, CGFloat x, CGFloat y) {
    child.translatesAutoresizingMaskIntoConstraints = NO;
    [parent addSubview:child];
    [NSLayoutConstraint activateConstraints:@[
        [child.leadingAnchor constraintEqualToAnchor:parent.leadingAnchor constant:x],
        [child.trailingAnchor constraintEqualToAnchor:parent.trailingAnchor constant:-x],
        [child.topAnchor constraintEqualToAnchor:parent.topAnchor constant:y],
        [child.bottomAnchor constraintEqualToAnchor:parent.bottomAnchor constant:-y],
    ]];
}

static NSStackView *Line(NSArray<NSView *> *views) {
    NSStackView *line = [NSStackView stackViewWithViews:views];
    line.distribution = NSStackViewDistributionFill;
    line.spacing = 6;
    return line;
}

static NSStackView *Column(NSArray<NSView *> *views) {
    NSStackView *column = [NSStackView stackViewWithViews:views];
    column.orientation = NSUserInterfaceLayoutOrientationVertical;
    column.alignment = NSLayoutAttributeLeading;
    column.spacing = 2;
    for (NSView *view in views)
        [view.widthAnchor constraintEqualToAnchor:column.widthAnchor].active = YES;
    return column;
}

@interface PreviewButton : NSButton
@property(nonatomic) BOOL hovered;
@end

@implementation PreviewButton
- (instancetype)initWithFrame:(NSRect)frame {
    if ((self = [super initWithFrame:frame])) {
        NSTrackingAreaOptions options =
            NSTrackingMouseEnteredAndExited | NSTrackingActiveAlways | NSTrackingInVisibleRect;
        [self addTrackingArea:[[NSTrackingArea alloc] initWithRect:NSZeroRect options:options
                                                             owner:self userInfo:nil]];
    }
    return self;
}
- (NSSize)intrinsicContentSize {
    return NSMakeSize(NSViewNoIntrinsicMetric, NSViewNoIntrinsicMetric);
}
- (BOOL)acceptsFirstResponder { return self.enabled; }
- (BOOL)canBecomeKeyView { return self.enabled && !self.hiddenOrHasHiddenAncestor; }
- (BOOL)becomeFirstResponder {
    BOOL accepted = [super becomeFirstResponder];
    if (accepted) [self scrollRectToVisible:self.bounds];
    return accepted;
}
- (NSView *)hitTest:(NSPoint)point { return [super hitTest:point] ? self : nil; }
- (void)mouseEntered:(NSEvent *)event { (void)event; self.hovered = YES; self.needsDisplay = YES; }
- (void)mouseExited:(NSEvent *)event { (void)event; self.hovered = NO; self.needsDisplay = YES; }
- (void)keyDown:(NSEvent *)event {
    if (event.keyCode != 36 && event.keyCode != 76) [super keyDown:event]; // Return, Enter
    else if (!event.isARepeat) [self performClick:nil];
}
- (NSBezierPath *)outline {
    CGFloat inset = NSWidth(self.bounds) > 100 ? 5 : 0;
    return [NSBezierPath bezierPathWithRoundedRect:NSInsetRect(self.bounds, inset, 0) xRadius:5 yRadius:5];
}
- (NSRect)focusRingMaskBounds { return self.bounds; }
- (void)drawFocusRingMask { [[self outline] fill]; }
- (void)drawRect:(NSRect)rect {
    if (self.enabled && (self.hovered || self.highlighted)) {
        [NSColor.quaternaryLabelColor setFill];
        [[self outline] fill];
    }
    [super drawRect:rect];
}
@end

@interface PreviewRows : NSStackView
@end

@implementation PreviewRows
- (BOOL)isFlipped { return YES; }
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)canBecomeKeyView { return NO; }
- (void)keyDown:(NSEvent *)event {
    if (event.keyCode == 125) [self.window selectNextKeyView:nil]; // Down
    else if (event.keyCode == 126) [self.window selectPreviousKeyView:nil]; // Up
    else [super keyDown:event];
}
@end

@interface PreviewMenu : NSObject <NSApplicationDelegate>
@property(nonatomic) void *context;
@property(nonatomic) BOOL pending, stopped;
@property(nonatomic) NSStatusItem *item;
@property(nonatomic) NSPopover *popover;
@property(nonatomic) PreviewRows *rows;
@property(nonatomic) NSMutableArray<PreviewButton *> *buttons;
@end

@implementation PreviewMenu
- (instancetype)initWithContext:(void *)context icon:(NSString *)path {
    if (!(self = [super init])) return nil;
    _context = context;
    _buttons = [NSMutableArray array];
    _rows = [PreviewRows new];
    _rows.orientation = NSUserInterfaceLayoutOrientationVertical;
    _rows.alignment = NSLayoutAttributeLeading;
    _rows.spacing = 0;
    _rows.edgeInsets = NSEdgeInsetsMake(6, 0, 6, 0);
    _rows.translatesAutoresizingMaskIntoConstraints = NO;

    NSScrollView *scroll = [[NSScrollView alloc] initWithFrame:NSMakeRect(0, 0, Width, RowHeight)];
    scroll.drawsBackground = NO;
    scroll.hasVerticalScroller = YES;
    scroll.autohidesScrollers = YES;
    scroll.scrollerStyle = NSScrollerStyleOverlay;
    scroll.automaticallyAdjustsContentInsets = NO;
    scroll.documentView = _rows;
    [NSLayoutConstraint activateConstraints:@[
        [_rows.topAnchor constraintEqualToAnchor:scroll.contentView.topAnchor],
        [_rows.leadingAnchor constraintEqualToAnchor:scroll.contentView.leadingAnchor],
        [_rows.widthAnchor constraintEqualToConstant:Width],
    ]];
    _popover = [NSPopover new];
    _popover.behavior = NSPopoverBehaviorTransient;
    _popover.animates = NO;
    _popover.contentViewController = [NSViewController new];
    _popover.contentViewController.view = scroll;

    _item = [NSStatusBar.systemStatusBar statusItemWithLength:NSSquareStatusItemLength];
    NSImage *icon = [[NSImage alloc] initWithContentsOfFile:path] ?: Symbol(@"bird");
    icon.size = NSMakeSize(18, 18);
    NSStatusBarButton *button = _item.button;
    button.image = icon;
    button.accessibilityLabel = @"BouBou Menu Preview";
    button.toolTip = @"BouBou Menu Preview";
    button.target = self;
    button.action = @selector(toggle:);
    [button sendActionOn:NSEventMaskLeftMouseDown];

    NSMenu *bar = [NSMenu new], *submenu = [NSMenu new];
    [submenu addItemWithTitle:@"Quit" action:@selector(quit:) keyEquivalent:@"q"].target = self;
    [bar addItemWithTitle:@"" action:nil keyEquivalent:@""].submenu = submenu;
    NSApp.mainMenu = bar;
    return self;
}

- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;
    dispatch_async(dispatch_get_main_queue(), ^{ // Let the status item get its position first.
        if (self.stopped) return;
        [self renderKeeping:nil keyboard:NO];
        [self show];
    });
}

- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    [self quit:sender];
    return NSTerminateCancel; // Unwind through preview_run instead of exiting the host process.
}

- (void)toggle:(id)sender {
    if (self.popover.shown) [self.popover performClose:sender];
    else [self show];
}

- (void)show {
    NSStatusBarButton *button = self.item.button;
    [NSApp activate];
    [self resize];
    [self.popover showRelativeToRect:button.bounds ofView:button preferredEdge:NSRectEdgeMinY];
    [self.rows.window makeKeyWindow];
    [self.rows.window recalculateKeyViewLoop];
    [self.rows.window makeFirstResponder:self.rows];
    [self updateHover];
}

- (void)updateHover {
    NSWindow *window = self.rows.window;
    if (!window) return;
    for (PreviewButton *button in self.buttons) {
        NSPoint point = [button convertPoint:window.mouseLocationOutsideOfEventStream fromView:nil];
        button.hovered = NSPointInRect(point, button.visibleRect);
        button.needsDisplay = YES;
    }
}

- (void)resize {
    NSScreen *screen = self.item.button.window.screen ?: NSScreen.mainScreen;
    CGFloat limit = MAX(NSHeight(screen.visibleFrame) - 32, 160);
    self.popover.contentSize = NSMakeSize(Width, MIN(self.rows.fittingSize.height, limit));
    [self.popover.contentViewController.view layoutSubtreeIfNeeded];
}

- (void)renderKeeping:(NSString *)identifier keyboard:(BOOL)keyboard {
    NSPoint origin = self.rows.enclosingScrollView.contentView.bounds.origin;
    for (NSView *view in self.rows.arrangedSubviews.copy) [view removeFromSuperview];
    [self.buttons removeAllObjects];
    preview_render(self.context, (__bridge void *)self);
    [self resize];

    PreviewButton *first = nil, *match = nil;
    for (PreviewButton *button in self.buttons) {
        if (!button.enabled) continue;
        if (!first) first = button;
        if (!match && [button.identifier isEqualToString:identifier ?: @""]) match = button;
    }
    NSWindow *window = self.rows.window;
    [window recalculateKeyViewLoop];
    [self.rows scrollPoint:match ? origin : NSZeroPoint];
    NSView *focus = keyboard ? (match ?: first) : nil;
    [window makeFirstResponder:focus ?: self.rows];
    [self updateHover];
}

- (void)activate:(PreviewButton *)sender {
    if (self.pending || self.stopped) return;
    self.pending = YES;
    int action = (int)sender.tag;
    NSString *identifier = sender.identifier;
    NSEventType type = NSApp.currentEvent.type;
    BOOL keyboard = type == NSEventTypeKeyDown || type == NSEventTypeKeyUp;
    dispatch_async(dispatch_get_main_queue(), ^{ // Replace rows after the button finishes tracking.
        if (self.stopped) return;
        if (preview_activate(self.context, action)) {
            [self quit:nil];
        } else {
            [self renderKeeping:identifier keyboard:keyboard];
            self.pending = NO;
        }
    });
}

- (void)quit:(id)sender {
    if (self.stopped) return;
    self.stopped = YES;
    [self.popover close];
    [NSApp stop:sender];
    // stop: takes effect only after the run loop handles another event.
    [NSApp postEvent:[NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint
                                   modifierFlags:0 timestamp:0 windowNumber:0 context:nil
                                         subtype:0 data1:0 data2:0] atStart:YES];
}

- (PreviewButton *)buttonFor:(NSString *)title label:(NSString *)label action:(int)action enabled:(BOOL)enabled {
    PreviewButton *button = [PreviewButton new];
    [button setButtonType:NSButtonTypeMomentaryChange];
    button.title = @"";
    button.bordered = NO;
    button.target = self;
    button.action = @selector(activate:);
    button.tag = action;
    button.enabled = enabled && action >= 0;
    button.identifier = [NSString stringWithFormat:@"%d-%@", action, title];
    button.accessibilityLabel = label;
    [self.buttons addObject:button];
    return button;
}

- (NSView *)transfer:(NSString *)title line:(NSView *)line value:(int)value paused:(BOOL)paused action:(int)action {
    NSProgressIndicator *bar = [NSProgressIndicator new];
    bar.style = NSProgressIndicatorStyleBar;
    bar.controlSize = NSControlSizeSmall;
    bar.indeterminate = NO;
    bar.doubleValue = value;
    bar.accessibilityLabel = title;
    NSString *label = [NSString stringWithFormat:@"%@ %@", paused ? @"Resume" : @"Pause", title];
    PreviewButton *control = [self buttonFor:title label:label action:action enabled:YES];
    control.image = Symbol(paused ? @"play.circle" : @"pause.circle");
    control.imagePosition = NSImageOnly;
    control.contentTintColor = NSColor.controlAccentColor;
    [control.widthAnchor constraintEqualToConstant:20].active = YES;
    [control.heightAnchor constraintEqualToConstant:20].active = YES;
    NSView *row = [NSView new];
    Pin(Column(@[line, Line(@[bar, control])]), row, Inset, 6);
    return row;
}

- (NSView *)rowOfKind:(int)kind title:(NSString *)title detail:(NSString *)detail value:(int)value paused:(BOOL)paused action:(int)action {
    NSFont *font = [NSFont menuFontOfSize:0], *small = [NSFont systemFontOfSize:NSFont.smallSystemFontSize];
    NSView *row = [NSView new];
    if (kind == KindSeparator) {
        NSBox *box = [NSBox new];
        box.boxType = NSBoxSeparator;
        [box.heightAnchor constraintEqualToConstant:1].active = YES;
        Pin(box, row, Inset, 4);
        return row;
    }
    if (kind == KindText) {
        NSMutableArray<NSView *> *texts = [NSMutableArray arrayWithObject:Paragraph(title, font, NSColor.labelColor)];
        if (detail.length) [texts addObject:Paragraph(detail, small, NSColor.secondaryLabelColor)];
        Pin(Column(texts), row, Inset, 8);
        return row;
    }

    BOOL ready = kind == KindHeader && [detail isEqualToString:@"Ready"], disabled = kind == KindDisabled;
    NSColor *color = disabled ? NSColor.disabledControlTextColor
                   : kind == KindDestructive ? NSColor.systemRedColor : NSColor.labelColor;
    NSTextField *name = Label(title, kind == KindHeader ? [NSFont boldSystemFontOfSize:font.pointSize] : font, color);
    [name setContentHuggingPriority:1 forOrientation:NSLayoutConstraintOrientationHorizontal];
    [name setContentCompressionResistancePriority:NSLayoutPriorityDefaultLow
                                   forOrientation:NSLayoutConstraintOrientationHorizontal];
    NSMutableArray<NSView *> *views = [NSMutableArray arrayWithObject:name];
    if (ready) [views addObject:Icon(Dot(NO), nil)];
    CGFloat textWidth = name.intrinsicContentSize.width;
    if (detail.length) {
        NSTextField *info = Label(detail, font, ready ? NSColor.systemGreenColor
                                              : kind == KindReconnect ? NSColor.systemRedColor
                                              : disabled ? color : NSColor.secondaryLabelColor);
        [info.widthAnchor constraintLessThanOrEqualToConstant:(Width - 2 * Inset) / 2].active = YES;
        textWidth += info.intrinsicContentSize.width;
        [views addObject:info];
    }
    if (kind == KindConnected) [views addObject:Icon(Dot(NO), @"Connected")];
    if (kind == KindActive) [views addObject:Icon(Dot(YES), @"Active")];
    if (kind == KindMore) [views addObject:Icon(Symbol(@"chevron.right"), nil)];
    if (kind == KindReconnect) {
        NSImageView *lost = Icon(Symbol(@"circle"), nil);
        lost.contentTintColor = NSColor.systemRedColor;
        [views addObject:lost];
    }
    if (kind == KindCheck && detail.length) {
        NSImageView *box = Icon(Symbol(value ? @"checkmark.square.fill" : @"square"), nil);
        if (value) box.contentTintColor = NSColor.controlAccentColor;
        [views insertObject:box atIndex:0];
    } else if (kind == KindCheck) {
        NSImageView *mark = Icon(Symbol(@"checkmark"), nil);
        mark.alphaValue = value ? 1 : 0; // Keep its space so toggling never moves the detail.
        [views addObject:mark];
    }

    NSStackView *line = Line(views);
    NSString *full = detail.length ? [NSString stringWithFormat:@"%@, %@", title, detail] : title;
    if (kind == KindTransfer) {
        row = [self transfer:title line:line value:value paused:paused action:action];
    } else {
        if (kind >= KindItem || action >= 0) {
            PreviewButton *button = [self buttonFor:title label:full action:action enabled:!disabled];
            button.accessibilityChildren = @[];
            if (kind == KindCheck) {
                button.accessibilityRole = NSAccessibilityCheckBoxRole;
                button.accessibilityValue = @(value != 0);
            }
            row = button;
        }
        Pin(line, row, Inset, 0);
        [row.heightAnchor constraintEqualToConstant:RowHeight].active = YES;
    }
    if (textWidth > Width - 2 * Inset - 40) row.toolTip = full;
    return row;
}
@end

void preview_row(void *view, int kind, const char *title, const char *detail, int value, bool paused, int action) {
    PreviewMenu *menu = (__bridge PreviewMenu *)view;
    NSView *row = [menu rowOfKind:kind title:String(title) detail:String(detail) value:value paused:paused action:action];
    [menu.rows addArrangedSubview:row];
    [row.widthAnchor constraintEqualToAnchor:menu.rows.widthAnchor].active = YES;
}

void preview_run(void *context, const char *icon_path) {
    @autoreleasepool {
        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
        PreviewMenu *menu = [[PreviewMenu alloc] initWithContext:context icon:String(icon_path)];
        app.delegate = menu;
        [app run];
        menu.stopped = YES;
        [menu.popover close];
        [NSStatusBar.systemStatusBar removeStatusItem:menu.item];
        app.delegate = nil;
        app.mainMenu = nil;
    }
}
