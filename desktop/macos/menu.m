#import <AppKit/AppKit.h>
#import "menu_icon.h"
#import <ServiceManagement/ServiceManagement.h>
#include <stdbool.h>

extern bool menu_changed(void *context);
extern void menu_render(void *context, void *view);
extern bool menu_activate(void *context, int action);
void menu_run(void *context, const void *svg, size_t length, bool preview);
void menu_row(void *view, int kind, const char *title, const char *detail, int value, bool paused, int action);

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

@interface MenuButton : NSButton
@property(nonatomic) BOOL hovered;
@end

@implementation MenuButton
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

@interface MenuRows : NSStackView
@end

@implementation MenuRows
- (BOOL)isFlipped { return YES; }
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)canBecomeKeyView { return NO; }
@end

@interface BouBouMenu : NSObject <NSApplicationDelegate, NSPopoverDelegate>
@property(nonatomic) void *context;
@property(nonatomic) BOOL pending, stopped, preview;
@property(nonatomic) id keys;
@property(nonatomic) NSTimer *refresh;
@property(nonatomic) NSEvent *dismissed;
@property(nonatomic) NSStatusItem *item;
@property(nonatomic) NSPopover *popover;
@property(nonatomic) MenuRows *rows;
@property(nonatomic) NSMutableArray<MenuButton *> *buttons;
@end

@implementation BouBouMenu
- (instancetype)initWithContext:(void *)context icon:(NSImage *)icon preview:(BOOL)preview {
    if (!(self = [super init])) return nil;
    _preview = preview;
    _context = context;
    _buttons = [NSMutableArray array];
    _rows = [MenuRows new];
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
    _popover.delegate = self;
    _popover.behavior = NSPopoverBehaviorTransient;
    _popover.animates = NO;
    _popover.contentViewController = [NSViewController new];
    _popover.contentViewController.view = scroll;

    _item = [NSStatusBar.systemStatusBar statusItemWithLength:NSSquareStatusItemLength];
    NSStatusBarButton *button = _item.button;
    button.image = icon;
    button.accessibilityLabel = preview ? @"BouBou Menu Preview" : @"BouBou menu";
    button.toolTip = button.accessibilityLabel;
    button.target = self;
    button.action = @selector(toggle:);
    [button sendActionOn:NSEventMaskLeftMouseDown | NSEventMaskRightMouseDown];

    NSMenu *bar = [NSMenu new], *submenu = [NSMenu new];
    [submenu addItemWithTitle:@"Quit" action:@selector(requestQuit:) keyEquivalent:@"q"].target = self;
    [bar addItemWithTitle:@"" action:nil keyEquivalent:@""].submenu = submenu;
    NSApp.mainMenu = bar;
    return self;
}

- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    __weak BouBouMenu *menu = self;
    self.keys = [NSEvent addLocalMonitorForEventsMatchingMask:NSEventMaskKeyDown handler:^NSEvent *(NSEvent *event) {
        return [menu handleKey:event] ? nil : event;
    }];
    BOOL login = [NSAppleEventManager.sharedAppleEventManager.currentAppleEvent
                  paramDescriptorForKeyword:keyAELaunchedAsLogInItem] != nil;
    if (self.preview || !login) {
        // The status item can have zero height until the system places it.
        [NSNotificationCenter.defaultCenter addObserver:self selector:@selector(placed:)
            name:NSWindowDidResizeNotification object:self.item.button.window];
        [self placed:nil];
    }
}

- (void)placed:(NSNotification *)note {
    NSWindow *window = self.item.button.window;
    if (NSIsEmptyRect(window.frame)) return;
    [NSNotificationCenter.defaultCenter removeObserver:self name:NSWindowDidResizeNotification object:window];
    dispatch_async(dispatch_get_main_queue(), ^{ if (!self.popover.shown) [self show]; });
}

- (BOOL)applicationShouldHandleReopen:(NSApplication *)sender hasVisibleWindows:(BOOL)visible {
    if (!self.popover.shown) [self show];
    return NO;
}

- (void)applicationWillTerminate:(NSNotification *)note {
    [self stop:nil];
    if (!self.preview) menu_activate(self.context, -4);
}

- (BOOL)handleKey:(NSEvent *)event {
    if (!self.popover.shown || self.stopped || self.pending) return NO;
    NSInteger key = event.keyCode;
    if (key == 53 || key == 123) { // Escape or Left
        if (event.isARepeat) return YES;
        if (menu_activate(self.context, -1)) [self.popover performClose:nil];
        else [self renderKeeping:nil keyboard:YES];
        return YES;
    }
    NSResponder *focused = self.rows.window.firstResponder;
    if (key == 124) { // Right
        if (!event.isARepeat && [focused isKindOfClass:MenuButton.class] &&
            [((MenuButton *)focused).accessibilityLabel isEqualToString:@"More"])
            [self activate:(MenuButton *)focused];
        return YES;
    }
    if (key != 125 && key != 126 && key != 48) return NO;
    BOOL up = key == 126 || (key == 48 && (event.modifierFlags & NSEventModifierFlagShift));
    NSInteger count = self.buttons.count;
    NSInteger index = [self.buttons indexOfObjectIdenticalTo:(MenuButton *)focused];
    if (index == NSNotFound) index = up ? 0 : -1;
    for (NSInteger i = 0; i < count; i++) {
        index = (index + (up ? -1 : 1) + count) % count;
        if (self.buttons[index].enabled) {
            [self.rows.window makeFirstResponder:self.buttons[index]];
            break;
        }
    }
    return YES;
}

- (void)requestQuit:(id)sender {
    if (self.stopped || self.pending || (NSApp.currentEvent.type == NSEventTypeKeyDown && NSApp.currentEvent.isARepeat)) return;
    if (menu_activate(self.context, -2)) [self stop:sender];
    else if (!self.popover.shown) [self show];
    else [self renderKeeping:nil keyboard:YES];
}

- (void)toggle:(id)sender {
    if (self.popover.shown) [self.popover performClose:sender];
    else if (NSApp.currentEvent != self.dismissed) [self show];
}

- (void)popoverDidClose:(NSNotification *)notification {
    self.dismissed = NSApp.currentEvent;
    [self.refresh invalidate];
    self.refresh = nil;
    if (!self.stopped && !self.pending) menu_activate(self.context, -3);
}

- (void)show {
    if (self.stopped) return;
    [self renderKeeping:nil keyboard:NO];
    NSStatusBarButton *button = self.item.button;
    [NSApp activate];
    [self resize];
    [self.popover showRelativeToRect:button.bounds ofView:button preferredEdge:NSRectEdgeMinY];
    [self.rows.window makeKeyWindow];
    [self.rows.window recalculateKeyViewLoop];
    [self.rows.window makeFirstResponder:self.rows];
    [self updateHover];
    if (self.preview) return;
    // Only poll when visible. The default run loop mode excludes button tracking.
    self.refresh = [NSTimer scheduledTimerWithTimeInterval:0.2 repeats:YES block:^(NSTimer *timer) {
        if (self.stopped || self.pending || !self.popover.shown) return;
        NSResponder *focus = self.rows.window.firstResponder;
        BOOL keyboard = [focus isKindOfClass:MenuButton.class];
        NSString *identifier = keyboard ? ((MenuButton *)focus).identifier : nil;
        [self renderKeeping:identifier keyboard:keyboard];
    }];
}

- (void)updateHover {
    NSWindow *window = self.rows.window;
    if (!window) return;
    for (MenuButton *button in self.buttons) {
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
    if (!menu_changed(self.context)) return;
    NSPoint origin = self.rows.enclosingScrollView.contentView.bounds.origin;
    for (NSView *view in self.rows.arrangedSubviews.copy) [view removeFromSuperview];
    [self.buttons removeAllObjects];
    menu_render(self.context, (__bridge void *)self);
    [self resize];

    MenuButton *first = nil, *match = nil;
    for (MenuButton *button in self.buttons) {
        if (!button.enabled) continue;
        if (!first) first = button;
        if (!match && [button.identifier isEqualToString:identifier ?: @""]) match = button;
    }
    NSWindow *window = self.rows.window;
    [window recalculateKeyViewLoop];
    [self.rows scrollPoint:match || !identifier ? origin : NSZeroPoint];
    NSView *focus = keyboard ? (match ?: first) : nil;
    [window makeFirstResponder:focus ?: self.rows];
    [self updateHover];
}

- (void)activate:(MenuButton *)sender {
    if (self.pending || self.stopped) return;
    self.pending = YES;
    int action = (int)sender.tag;
    NSString *identifier = sender.identifier;
    NSEventType type = NSApp.currentEvent.type;
    BOOL keyboard = type == NSEventTypeKeyDown || type == NSEventTypeKeyUp;
    dispatch_async(dispatch_get_main_queue(), ^{ // Replace rows after the button finishes tracking.
        if (self.stopped) return;
        if (!self.popover.shown) { self.pending = NO; return; }
        if (menu_activate(self.context, action)) {
            [self stop:nil];
        } else {
            if (!self.popover.shown) menu_activate(self.context, -3);
            else [self renderKeeping:identifier keyboard:keyboard];
            self.pending = NO;
        }
    });
}

- (void)stop:(id)sender {
    if (self.stopped) return;
    self.stopped = YES;
    if (self.keys) [NSEvent removeMonitor:self.keys];
    [NSNotificationCenter.defaultCenter removeObserver:self];
    [self.refresh invalidate];
    [self.popover close];
    [NSApp stop:sender];
    // stop: takes effect only after the run loop handles another event.
    [NSApp postEvent:[NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint
                                   modifierFlags:0 timestamp:0 windowNumber:0 context:nil
                                         subtype:0 data1:0 data2:0] atStart:YES];
}

- (MenuButton *)buttonFor:(NSString *)title label:(NSString *)label action:(int)action enabled:(BOOL)enabled {
    MenuButton *button = [MenuButton new];
    [button setButtonType:NSButtonTypeMomentaryChange];
    button.title = @"";
    button.bordered = NO;
    button.target = self;
    button.action = @selector(activate:);
    button.tag = action;
    button.enabled = enabled && action >= 0;
    button.identifier = title;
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
    MenuButton *control = [self buttonFor:title label:label action:action enabled:YES];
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
            MenuButton *button = [self buttonFor:title label:full action:action enabled:!disabled];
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

void menu_row(void *view, int kind, const char *title, const char *detail, int value, bool paused, int action) {
    BouBouMenu *menu = (__bridge BouBouMenu *)view;
    NSView *row = [menu rowOfKind:kind title:String(title) detail:String(detail) value:value paused:paused action:action];
    [menu.rows addArrangedSubview:row];
    [row.widthAnchor constraintEqualToAnchor:menu.rows.widthAnchor].active = YES;
}

void menu_run(void *context, const void *svg, size_t length, bool preview) {
    @autoreleasepool {
        if (!preview) {
            // The desktop never forwards conversation diagnostics to Console.
            freopen("/dev/null", "w", stdout);
            freopen("/dev/null", "w", stderr);
        }
        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
        BouBouMenu *menu = [[BouBouMenu alloc] initWithContext:context icon:BouBouMenuIcon(svg, length) preview:preview];
        app.delegate = menu;
        [app run];
        [menu stop:nil];
        [menu.popover close];
        [NSStatusBar.systemStatusBar removeStatusItem:menu.item];
        app.delegate = nil;
        app.mainMenu = nil;
    }
}

bool bou_installed(void) {
    @autoreleasepool {
        NSURL *url = NSBundle.mainBundle.bundleURL.URLByResolvingSymlinksInPath;
        NSString *folder = url.URLByDeletingLastPathComponent.path;
        NSFileManager *fm = NSFileManager.defaultManager;
        return ([folder isEqual:@"/Applications"] ||
                [folder isEqual:[NSHomeDirectory() stringByAppendingPathComponent:@"Applications"]])
                && [fm isWritableFileAtPath:folder] && [fm isWritableFileAtPath:url.path];
    }
}

bool bou_paused(void) {
    return [NSUserDefaults.standardUserDefaults boolForKey:@"Paused"];
}

void bou_pause(bool paused) {
    [NSUserDefaults.standardUserDefaults setBool:paused forKey:@"Paused"];
}

bool bou_login(void) {
    return SMAppService.mainAppService.status == SMAppServiceStatusEnabled;
}

void bou_toggle_login(void) {
    SMAppService *service = SMAppService.mainAppService;
    NSError *error = nil;
    if (service.status == SMAppServiceStatusRequiresApproval) [SMAppService openSystemSettingsLoginItems];
    else if (service.status == SMAppServiceStatusEnabled) [service unregisterAndReturnError:&error];
    else [service registerAndReturnError:&error];
    if (error) [[NSAlert alertWithError:error] runModal];
}


void bou_open(const char *url) {
    NSWorkspace *workspace = NSWorkspace.sharedWorkspace;
    if (url) [workspace openURL:[NSURL URLWithString:String(url)]];
    else [workspace openURL:[NSBundle.mainBundle.resourceURL URLByAppendingPathComponent:@"licenses"]];
}

void bou_reports(void) {
    NSURL *root = [[NSFileManager.defaultManager URLsForDirectory:NSApplicationSupportDirectory
        inDomains:NSUserDomainMask].firstObject URLByAppendingPathComponent:@"boubou/reports"];
    [NSFileManager.defaultManager createDirectoryAtURL:root withIntermediateDirectories:YES attributes:nil error:nil];
    [NSWorkspace.sharedWorkspace openURL:root];
}
