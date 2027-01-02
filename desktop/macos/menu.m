#import <AppKit/AppKit.h>
#import <ServiceManagement/ServiceManagement.h>
#import "menu_icon.h"

extern void menu_render(void *context, void *view);
extern bool menu_activate(void *context, int index, bool submenu);
extern void menu_open(void *context);
extern void menu_shutdown(void *context);
extern bool menu_can_stop(void *context);

enum { KindHeader, KindConnected, KindActive, KindTransfer, KindText, KindItem, KindMore,
       KindCheck, KindDestructive, KindDisabled, KindSeparator };
static const CGFloat Width = 312, Inset = 16;

static NSString *String(const char *text) {
    return [NSString stringWithUTF8String:text] ?: @"";
}

static NSTextField *Label(NSString *text, NSFont *font, NSColor *color) {
    NSTextField *field = [NSTextField labelWithString:text];
    field.font = font;
    field.textColor = color;
    field.lineBreakMode = NSLineBreakByTruncatingTail;
    [field sizeToFit];
    return field;
}

static NSImageView *Dot(BOOL halo, BOOL offline, NSString *label) {
    NSImage *image = [NSImage imageWithSize:NSMakeSize(14,14) flipped:NO drawingHandler:^BOOL(NSRect rect) {
        if (halo) {
            [[NSColor.systemGreenColor colorWithAlphaComponent:0.25] setFill];
            [[NSBezierPath bezierPathWithOvalInRect:rect] fill];
        }
        [(offline ? NSColor.secondaryLabelColor : NSColor.systemGreenColor) setFill];
        [[NSBezierPath bezierPathWithOvalInRect:NSInsetRect(rect, 3.5, 3.5)] fill];
        return YES;
    }];
    NSImageView *dot = [NSImageView imageViewWithImage:image];
    dot.accessibilityElement = label != nil;
    dot.accessibilityLabel = label;
    return dot;
}

static BOOL Activates(NSEvent *event) {
    return event.keyCode == 36 || event.keyCode == 76 || event.keyCode == 49;
}

static BOOL RepeatedActivation(NSEvent *event) {
    if (event.type == NSEventTypeKeyDown) return Activates(event) && event.isARepeat;
    return (event.type == NSEventTypeLeftMouseDown || event.type == NSEventTypeLeftMouseUp)
        && event.clickCount > 1;
}

static void Highlight(NSView *view) {
    [NSColor.quaternaryLabelColor setFill];
    [[NSBezierPath bezierPathWithRoundedRect:NSInsetRect(view.bounds,5,0) xRadius:7 yRadius:7] fill];
}

// A tab in a native title reserves a shortcut column. These buttons instead
// use the same right inset as a progress value.
@interface ActionRow : NSButton
@end

@implementation ActionRow
- (NSView *)hitTest:(NSPoint)point { return [super hitTest:point] ? self : nil; }
- (void)mouseUp:(NSEvent *)event {
    // A drag from the menu bar ends here without a button mouseDown.
    NSPoint point = [self convertPoint:event.locationInWindow fromView:nil];
    if (RepeatedActivation(event) || !NSPointInRect(point, self.bounds)) return;
    NSMenuItem *item = self.enclosingMenuItem;
    // AppKit dismisses the menu at the end of the drag, before navigation.
    [NSRunLoop.mainRunLoop performBlock:^{
        if (item.menu) [NSApp sendAction:item.action to:item.target from:item];
    }];
}
- (void)keyDown:(NSEvent *)event {
    if (Activates(event)) {
        if (!event.isARepeat) [self performClick:nil];
    } else [super keyDown:event];
}
- (void)drawRect:(NSRect)rect {
    if (self.enclosingMenuItem.highlighted || self.highlighted) Highlight(self);
}
@end

@interface TransferRow : NSView
@property(nonatomic) NSButton *control;
@property(nonatomic) NSProgressIndicator *bar;
@property(nonatomic) NSTextField *amount;
@end

@implementation TransferRow
- (BOOL)acceptsFirstResponder { return self.control != nil; }
- (void)update:(NSString *)detail percent:(int)percent paused:(BOOL)paused {
    self.amount.stringValue = detail;
    self.bar.doubleValue = percent;
    if (!self.control) return;
    self.control.image = [NSImage imageWithSystemSymbolName:paused ? @"play.circle" : @"pause.circle"
                                  accessibilityDescription:nil];
    self.control.accessibilityLabel = [NSString stringWithFormat:@"%@ %@", paused ? @"Resume" : @"Pause", self.bar.accessibilityLabel];
}
- (void)keyDown:(NSEvent *)event {
    if (Activates(event)) {
        if (!event.isARepeat) [self.control performClick:nil];
    } else [super keyDown:event];
}
- (void)drawRect:(NSRect)rect {
    if (self.enclosingMenuItem.highlighted) Highlight(self);
}
@end

// AppKit owns the menu. Give status, progress and inline actions one layout.
static NSView *Status(int kind, NSString *title, NSString *detail, int percent, BOOL paused, id target) {
    NSFont *font = [NSFont menuFontOfSize:0];
    BOOL header = kind == KindHeader, transfer = kind == KindTransfer;
    BOOL ready = header && [detail isEqual:@"Ready"];
    BOOL offline = header && [detail isEqual:@"Offline"];
    BOOL action = kind == KindItem;
    CGFloat height = header ? 34 : transfer ? 53 : 28;
    NSView *view = transfer ? [TransferRow new] : action ? [ActionRow new] : [NSView new];
    if (action) {
        NSButton *button = (NSButton *)view;
        button.title = @"";
        button.bordered = NO;
        button.target = target;
        button.action = @selector(press:);
        button.accessibilityLabel = [NSString stringWithFormat:@"%@, %@",title,detail];
    }
    view.frame = NSMakeRect(0,0,Width,height);
    view.autoresizingMask = NSViewWidthSizable;
    if ((kind == KindText && !detail.length) || (header && ![title isEqual:@"BouBou"])) {
        NSTextField *text = [NSTextField wrappingLabelWithString:title];
        text.font = header ? [NSFont boldSystemFontOfSize:font.pointSize] : font;
        text.preferredMaxLayoutWidth = Width - 2 * Inset;
        text.frame = NSMakeRect(Inset-2, 7, Width - 2 * Inset+4, text.fittingSize.height);
        text.autoresizingMask = NSViewWidthSizable;
        [view setFrameSize:NSMakeSize(Width, NSHeight(text.frame) + 14)];
        [view addSubview:text];
        return view;
    }
    CGFloat center = transfer ? height - 14 : height / 2;
    CGFloat end = Width - Inset;
    if (detail.length) {
        NSFont *size = transfer ? [NSFont systemFontOfSize:12] : font;
        NSTextField *info = Label(detail, size, ready ? NSColor.systemGreenColor : action ? NSColor.labelColor : NSColor.secondaryLabelColor);
        NSSize bounds = info.frame.size;
        bounds.width = MIN(bounds.width, Width / 2);
        if (transfer) {
            bounds.width = MAX(115, bounds.width);
            info.alignment = NSTextAlignmentRight;
            ((TransferRow *)view).amount = info;
        }
        end -= bounds.width;
        info.frame = NSMakeRect(end, round(center - bounds.height/2), bounds.width, bounds.height);
        info.autoresizingMask = NSViewMinXMargin;
        if (kind == KindText && [detail isEqual:@"Waiting"]) {
            view.toolTip = @"Waiting for memory";
            info.accessibilityLabel = view.toolTip;
        }
        [view addSubview:info];
        end -= 6;
    }
    if (ready || offline || kind == KindConnected || kind == KindActive) {
        NSImageView *dot = Dot(kind == KindActive, offline, header ? nil : kind == KindActive ? @"Active" : @"Connected");
        dot.frame = NSMakeRect(end - 14, center - 7, 14, 14);
        dot.autoresizingMask = NSViewMinXMargin;
        [view addSubview:dot];
        end -= 20;
    }
    NSTextField *name = Label(title, header ? [NSFont boldSystemFontOfSize:font.pointSize] : font, NSColor.labelColor);
    if (NSWidth(name.frame) > end - Inset) {
        name.toolTip = title;
        // Keep a suffix that distinguishes otherwise identical app names.
        name.lineBreakMode = NSLineBreakByTruncatingMiddle;
    }
    name.frame = NSMakeRect(Inset-2, round(center - NSHeight(name.frame)/2), end - Inset+2, NSHeight(name.frame));
    name.autoresizingMask = NSViewWidthSizable;
    [view addSubview:name];
    if (transfer) {
        NSProgressIndicator *bar = [NSProgressIndicator new];
        bar.controlSize = NSControlSizeMini;
        bar.indeterminate = NO;
        ((TransferRow *)view).bar = bar;
        bar.doubleValue = percent;
        bar.frame = NSMakeRect(Inset, 11, Width - 2*Inset - (target ? 26 : 0), 8);
        bar.autoresizingMask = NSViewWidthSizable;
        bar.accessibilityLabel = title;
        [view addSubview:bar];
        if (!target) return view;
        NSButton *control = [NSButton new];
        control.target = target;
        control.action = @selector(press:);
        control.imagePosition = NSImageOnly;
        control.symbolConfiguration = [NSImageSymbolConfiguration configurationWithPointSize:14 weight:NSFontWeightRegular];
        control.bordered = NO;
        control.focusRingType = NSFocusRingTypeNone;
        control.contentTintColor = NSColor.secondaryLabelColor;
        control.frame = NSMakeRect(Width - Inset - 20, 5, 20, 20);
        control.autoresizingMask = NSViewMinXMargin;
        ((TransferRow *)view).control = control;
        [(TransferRow *)view update:detail percent:percent paused:paused];
        [view addSubview:control];
    }
    return view;
}

@interface BouBouMenu : NSObject <NSApplicationDelegate, NSMenuDelegate>
@property(nonatomic) void *context;
@property(nonatomic) BOOL preview, stopped, reset, tracking, launching;
@property(nonatomic) NSTimeInterval deadline;
@property(nonatomic, strong) NSRunningApplication *launcher;
@property(nonatomic) NSStatusItem *item;
@property(nonatomic) NSMenu *root, *more;
@property(nonatomic) NSTimer *timer;
@end

// AppKit must receive the initial Open event before we poll for Quit.
// Capture the login flag now, but wait for approval before showing a menu.
static BOOL FinishAppLaunch(void) {
    static BOOL login;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
        NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
        id observer = [center addObserverForName:NSApplicationDidFinishLaunchingNotification object:app
            queue:nil usingBlock:^(NSNotification *note) {
                NSAppleEventDescriptor *event = NSAppleEventManager.sharedAppleEventManager.currentAppleEvent;
                login = event.eventID == kAEOpenApplication &&
                    [event paramDescriptorForKeyword:keyAEPropData].enumCodeValue == keyAELaunchedAsLogInItem;
            }];
        [app finishLaunching];
        [center removeObserver:observer];
    });
    return login;
}

@implementation BouBouMenu
- (void)install:(BOOL)login {
    self.reset = !self.preview;
    self.root = [NSMenu new];
    self.root.minimumWidth = Width;
    self.root.autoenablesItems = NO;
    self.root.delegate = self;
    self.item.menu = self.root;
    if (self.preview || (!login && ![NSProcessInfo.processInfo.arguments containsObject:@"--background"])) {
        self.launching = YES;
        // AppKit can resize the item at the screen origin before moving it
        // into the menu bar. Opening there would anchor the menu on the left.
        [NSNotificationCenter.defaultCenter addObserver:self selector:@selector(placed:)
            name:NSWindowDidMoveNotification object:self.item.button.window];
        [self placed:nil];
    }
}

- (void)placed:(NSNotification *)note {
    NSWindow *window = self.item.button.window;
    if (!NSIntersectsRect(window.frame, window.screen.frame)) return;
    [NSNotificationCenter.defaultCenter removeObserver:self name:NSWindowDidMoveNotification object:window];
    // A slow status item consumes the grace period. Never delay it again.
    NSTimeInterval delay = MAX(0, self.deadline - NSProcessInfo.processInfo.systemUptime);
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, delay * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
        NSRunningApplication *current = NSWorkspace.sharedWorkspace.frontmostApplication;
        if (self.launching && (self.preview || [self.launcher isEqual:current] ||
                              [current isEqual:NSRunningApplication.currentApplication])) {
            [self show];
        }
    });
}

- (void)show {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (!self.stopped && !self.tracking) [self.item.button performClick:nil];
    });
}

- (BOOL)applicationShouldHandleReopen:(NSApplication *)sender hasVisibleWindows:(BOOL)visible {
    self.launching = NO;
    [self show];
    return NO;
}

- (void)menuNeedsUpdate:(NSMenu *)menu {
    if (self.reset && !self.tracking) {
        menu_open(self.context);
        self.reset = NO;
    }
    [self refresh];
}

- (void)refresh {
    menu_render(self.context, (__bridge void *)self);
}

- (void)menuWillOpen:(NSMenu *)menu {
    self.launching = NO;
    self.tracking = YES;
    if (self.preview) return;
    self.timer = [NSTimer timerWithTimeInterval:0.2 repeats:YES block:^(__unused NSTimer *timer) {
        if (!NSEvent.pressedMouseButtons && !self.root.highlightedItem.submenu) [self refresh];
        // Menu tracking holds back Apple Events such as Quit. Looking for the next
        // event delivers them and leaves keys and clicks to the menu.
        [NSApp nextEventMatchingMask:NSEventMaskAny untilDate:nil
                              inMode:NSEventTrackingRunLoopMode dequeue:NO];
    }];
    [NSRunLoop.mainRunLoop addTimer:self.timer forMode:NSEventTrackingRunLoopMode];
}

- (void)menuDidClose:(NSMenu *)menu {
    self.tracking = NO;
    self.reset = YES;
    [self.timer invalidate];
    self.timer = nil;
}

- (void)press:(NSButton *)button {
    NSMenuItem *item = button.enclosingMenuItem;
    if (!item || item.menu != self.root || RepeatedActivation(NSApp.currentEvent)) return;
    BOOL leaves = item.representedObject != nil;
    if (leaves) [self.root cancelTracking];
    menu_activate(self.context, (int)item.tag, false);
    if (!leaves) [self refresh];
}

- (void)choose:(NSMenuItem *)sender {
    if (!sender.menu || self.stopped) return;
    if (RepeatedActivation(NSApp.currentEvent)) {
        self.reset = NO;
        [self show];
        return;
    }
    BOOL submenu = sender.menu == self.more;
    if (menu_activate(self.context, (int)sender.tag, submenu)) {
        [self stop];
        return;
    }
    // A native menu dismisses before sending its action. Only navigation and
    // in-menu confirmations reopen it. A system destination gets the focus.
    if (sender.representedObject) return;
    self.reset = NO;
    [self show];
}

- (void)stop {
    if (self.stopped) return;
    self.stopped = YES;
    [self.timer invalidate];
    [NSNotificationCenter.defaultCenter removeObserver:self];
    [self.root cancelTracking];
    [NSApp stop:nil];
    [NSApp postEvent:[NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint
        modifierFlags:0 timestamp:0 windowNumber:0 context:nil subtype:0 data1:0 data2:0] atStart:YES];
}

- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    NSAppleEventDescriptor *event = NSAppleEventManager.sharedAppleEventManager.currentAppleEvent;
    // The OS also uses this callback for session termination. Never veto logout or shutdown.
    AEKeyword reason = [[event attributeDescriptorForKeyword:kAEQuitReason] typeCodeValue];
    if (reason == kAEReallyLogOut || reason == kAERestart || reason == kAEShutDown) return NSTerminateNow;
    return self.preview || menu_can_stop(self.context) ? NSTerminateNow : NSTerminateCancel;
}

- (void)applicationWillTerminate:(NSNotification *)note {
    [self stop];
    menu_shutdown(self.context);
}
@end

void menu_reset(void *view) {
    BouBouMenu *host = (__bridge BouBouMenu *)view;
    [host.root removeAllItems];
    host.more = nil;
}

void menu_row(void *view, int kind, const char *name, const char *info, int value, bool paused,
              int index, bool enabled, bool submenu, bool leaves) {
    BouBouMenu *host = (__bridge BouBouMenu *)view;
    NSMenu *menu = submenu ? host.more : host.root;
    if (kind == KindSeparator) { [menu addItem:NSMenuItem.separatorItem]; return; }
    NSString *title = String(name), *detail = String(info);
    BOOL shortcut = [detail isEqualToString:@"⌘Q"];
    NSMenuItem *item;
    if (!submenu && index < menu.numberOfItems) {
        item = [menu itemAtIndex:index];
        item.title = title;
    } else {
        item = [menu addItemWithTitle:title action:enabled ? @selector(choose:) : nil
                       keyEquivalent:shortcut ? @"q" : @""];
        item.target = host;
        item.enabled = enabled;
        item.tag = index;
    }
    if (leaves && !host.preview) item.representedObject = @YES;
    if (kind == KindMore) {
        item.action = nil;
        host.more = [NSMenu new];
        host.more.autoenablesItems = NO;
        item.submenu = host.more;
    } else if (kind == KindItem && !submenu && detail.length && !shortcut) {
        item.view = Status(kind, title, detail, 0, NO, host);
    } else if (kind <= KindText) {
        if (kind == KindTransfer && [item.view isKindOfClass:TransferRow.class]
                && [((TransferRow *)item.view).bar.accessibilityLabel isEqual:title]) {
            [(TransferRow *)item.view update:detail percent:value paused:paused];
        } else {
            item.view = Status(kind,title,detail,value,paused,enabled ? host : nil);
        }
        if (kind == KindTransfer && enabled) {
            item.accessibilityLabel = [NSString stringWithFormat:@"%@, %@, %@",title,detail,paused ? @"Resume" : @"Pause"];
        }
    } else {
        if (kind == KindCheck) item.state = value ? NSControlStateValueOn : NSControlStateValueOff;
        if (kind == KindDestructive) {
            item.attributedTitle = [[NSAttributedString alloc] initWithString:title
                attributes:@{NSForegroundColorAttributeName:NSColor.systemRedColor}];
        } else if (detail.length && !shortcut) {
            NSMutableParagraphStyle *style = [NSMutableParagraphStyle new];
            style.tabStops = @[[[NSTextTab alloc] initWithTextAlignment:NSTextAlignmentRight location:Width-2*Inset-16 options:@{}]];
            NSString *line = [NSString stringWithFormat:@"%@\t%@",title,detail];
            NSMutableAttributedString *text = [[NSMutableAttributedString alloc] initWithString:line
                attributes:@{NSParagraphStyleAttributeName:style, NSFontAttributeName:[NSFont menuFontOfSize:0]}];
            [text addAttribute:NSForegroundColorAttributeName
                        value:NSColor.secondaryLabelColor
                        range:NSMakeRange(title.length+1,detail.length)];
            item.attributedTitle = text;
            item.accessibilityLabel = [NSString stringWithFormat:@"%@, %@",title,detail];
        }
    }
}

// Allow Quit Apple Events through while the installed app checks its release.
void bou_poll(void) {
    @autoreleasepool {
        FinishAppLaunch();
        [NSApp nextEventMatchingMask:0
            untilDate:[NSDate dateWithTimeIntervalSinceNow:0.05] inMode:NSDefaultRunLoopMode dequeue:NO];
    }
}

void menu_run(void *context, const void *svg, size_t length, bool preview) {
    @autoreleasepool {
        BouBouMenu *menu = [BouBouMenu new];
        if (!preview) {
            menu.launcher = NSWorkspace.sharedWorkspace.frontmostApplication;
            menu.deadline = NSProcessInfo.processInfo.systemUptime + 0.2;
        }
        BOOL login = FinishAppLaunch();
        menu.context = context;
        menu.preview = preview;
        menu.item = [NSStatusBar.systemStatusBar statusItemWithLength:NSSquareStatusItemLength];
        menu.item.button.image = BouBouMenuIcon(svg, length);
        menu.item.button.accessibilityLabel = preview ? @"BouBou Menu Preview" : @"BouBou menu";
        menu.item.button.toolTip = menu.item.button.accessibilityLabel;
        NSApp.delegate = menu;
        [menu install:login];
        [NSApp run];
        [menu stop];
        [NSStatusBar.systemStatusBar removeStatusItem:menu.item];
        NSApp.delegate = nil;
    }
}

// Match the installed copy by URL. Never send a termination request to an
// unrelated program, including another installer running from its disk image.
bool bou_running(const char *path, bool stop) {
    @autoreleasepool {
        for (NSRunningApplication *app in
             [NSRunningApplication runningApplicationsWithBundleIdentifier:@"ai.entropy.boubou"]) {
            if ([app.bundleURL.URLByResolvingSymlinksInPath.path isEqual:String(path)] &&
                app.processIdentifier != NSRunningApplication.currentApplication.processIdentifier) {
                return !stop || [app terminate];
            }
        }
        return false;
    }
}

void bou_error(const char *message) {
    @autoreleasepool {
        FinishAppLaunch();
        NSAlert *alert = [NSAlert new];
        alert.messageText = String(message);
        alert.window.preventsApplicationTerminationWhenModal = NO;
        [alert runModal];
    }
}

// A modal alert must not run a nested event loop inside the menu callback.
void bou_path_error(const char *message) {
    NSString *text = String(message);
    dispatch_async(dispatch_get_main_queue(), ^{ bou_error(text.UTF8String); });
}

// Login can run before Finder. Leave the previous bundle in place on failure.
bool bou_trash(const char *path) {
    @autoreleasepool {
        NSURL *url = [NSURL fileURLWithPath:String(path)];
        return [NSFileManager.defaultManager trashItemAtURL:url resultingItemURL:NULL error:NULL];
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
    // The alert starts a nested event loop. Finish the Rust action first.
    if (error) dispatch_async(dispatch_get_main_queue(), ^{
        [[NSAlert alertWithError:error] runModal];
    });
}


void bou_open(const char *url) {
    [NSWorkspace.sharedWorkspace openURL:[NSURL URLWithString:String(url)]];
}

void bou_prepare(void) {
    // Offer once. A later launch must never undo the person's login setting.
    NSUserDefaults *prefs = NSUserDefaults.standardUserDefaults;
    if (![prefs boolForKey:@"OfferedLogin"]) {
        SMAppService *service = SMAppService.mainAppService;
        SMAppServiceStatus status = service.status;
        if (status == SMAppServiceStatusEnabled || status == SMAppServiceStatusRequiresApproval ||
            [service registerAndReturnError:NULL]) {
            [prefs setBool:YES forKey:@"OfferedLogin"];
        }
    }
    // CLI diagnostics can include conversation text.
    freopen("/dev/null", "w", stdout);
    freopen("/dev/null", "w", stderr);
}
