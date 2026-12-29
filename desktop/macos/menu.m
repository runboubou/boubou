#import <AppKit/AppKit.h>
#import <ServiceManagement/ServiceManagement.h>
#import <sys/sysctl.h>

extern void bou_start(bool paused);
extern void bou_action(unsigned char command);
extern bool bou_remove(void);
extern bool bou_activity(void *rows, void (*add)(void *rows, const char *text, uint64_t token, unsigned char action));
extern bool bou_control(uint64_t token, unsigned char action);

// One status row. A nonzero action names the control that its token allows.
@interface BouRow : NSObject
@property(copy) NSString *text;
@property uint64_t token;
@property unsigned char action;
@end

@implementation BouRow
// A controlled row stays the same one while its progress changes.
- (BOOL)isEqual:(id)object {
    if (![object isKindOfClass:BouRow.class]) return NO;
    BouRow *other = object;
    return _token == other.token && _action == other.action && (_action || [_text isEqual:other.text]);
}

- (NSUInteger)hash {
    return _token;
}
@end

static void addRow(void *rows, const char *text, uint64_t token, unsigned char action) {
    BouRow *row = [BouRow new];
    row.text = @(text);
    row.token = token;
    row.action = action;
    [(__bridge NSMutableArray<BouRow *> *)rows addObject:row];
}

static NSURL *dataFolder(void) {
    return [[NSFileManager.defaultManager URLsForDirectory:NSApplicationSupportDirectory
                                                 inDomains:NSUserDomainMask].firstObject
            URLByAppendingPathComponent:@"boubou"];
}

static NSURL *downloads(void) {
    return [dataFolder() URLByAppendingPathComponent:@"desktop/qwen"];
}

static NSTextField *label(CGFloat size, NSFontWeight weight) {
    NSTextField *field = [NSTextField wrappingLabelWithString:@""];
    field.font = [NSFont systemFontOfSize:size weight:weight];
    return field;
}

static NSMenuItem *item(NSMenu *menu, NSString *title, SEL action) {
    return [menu addItemWithTitle:title action:action keyEquivalent:@""];
}

@interface BouBou : NSObject <NSApplicationDelegate, NSMenuDelegate>
@end

@implementation BouBou {
    NSStatusItem *_icon;
    NSMenuItem *_header, *_show, *_login, *_remove;
    NSWindow *_window;
    NSTextField *_title, *_detail, *_amount, *_percent;
    NSProgressIndicator *_progress;
    NSButton *_preference, *_retry, *_action;
    NSString *_state;
    NSMutableArray<NSMenuItem *> *_activity;
    NSTimer *_refresh;
    BOOL _initial, _installed, _started;
}

- (void)applicationDidFinishLaunching:(NSNotification *)note {
    NSBundle *bundle = NSBundle.mainBundle;
    NSURL *url = bundle.bundleURL.URLByResolvingSymlinksInPath;
    NSString *folder = url.URLByDeletingLastPathComponent.path;
    NSFileManager *fm = NSFileManager.defaultManager;
    _installed = ([folder isEqual:@"/Applications"] ||
                  [folder isEqual:[NSHomeDirectory() stringByAppendingPathComponent:@"Applications"]])
                  && [fm isWritableFileAtPath:folder] && [fm isWritableFileAtPath:url.path];
    _icon = [NSStatusBar.systemStatusBar statusItemWithLength:NSSquareStatusItemLength];
    NSImage *bird = [[NSImage alloc] initWithContentsOfURL:[bundle URLForResource:@"Menu" withExtension:@"ico"]];
    bird.size = NSMakeSize(17, 17);
    _icon.button.image = bird ?: NSApp.applicationIconImage;
    [_icon.button setAccessibilityLabel:@"BouBou menu"];
    _activity = [NSMutableArray new];
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"BouBou"];
    menu.minimumWidth = 260;
    menu.delegate = self;
    _header = item(menu, @"BouBou", nil);
    _show = item(menu, @"Show setup", @selector(reveal:));
    _login = item(menu, @"Open at Login", @selector(login:));
    [menu addItem:NSMenuItem.separatorItem];
    item(menu, @"Open reports folder", @selector(reports:));
    item(menu, @"Licenses", @selector(licenses:));
    item(menu, @"Check for updates", @selector(updates:));
    _remove = item(menu, @"Remove downloaded files…", @selector(remove:));
    [menu addItem:NSMenuItem.separatorItem];
    item(menu, @"Quit BouBou", @selector(terminate:)).keyEquivalent = @"q";
    _icon.menu = menu;
    [self makeWindow];
    if (!_installed) {
        [self update:@"Move BouBou" detail:@"Move BouBou to Applications or your own Applications folder, then open it there." done:0 total:0];
        [self reveal:nil];
        return;
    }
    BOOL login = [NSAppleEventManager.sharedAppleEventManager.currentAppleEvent
                  paramDescriptorForKeyword:keyAELaunchedAsLogInItem] != nil;
    bool paused = [NSUserDefaults.standardUserDefaults boolForKey:@"Paused"];
    bou_start(paused);
    _started = YES;
    if (paused) {
        [self update:@"Paused" detail:@"" done:0 total:0];
    } else if (login) {
        [self update:@"Standby" detail:@"Open BouBou to check local files." done:0 total:0];
    } else {
        [self update:@"Checking" detail:@"" done:0 total:0];
        bou_action('s');
    }
    if (!login) {
        _initial = YES;
        [_window orderFront:nil];
    }
}

- (void)makeWindow {
    _window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 390, 288)
        styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskMiniaturizable
        backing:NSBackingStoreBuffered defer:NO];
    _window.title = @"BouBou";
    _window.releasedWhenClosed = NO;
    NSTextField *hardware = label(12, NSFontWeightRegular);
    char chip[128] = "Apple silicon";
    size_t size = sizeof(chip);
    sysctlbyname("machdep.cpu.brand_string", chip, &size, NULL, 0);
    hardware.stringValue = [NSString stringWithFormat:@"%s · %llu GB", chip,
                            NSProcessInfo.processInfo.physicalMemory >> 30];
    hardware.textColor = NSColor.secondaryLabelColor;
    _title = label(22, NSFontWeightBold);
    _detail = label(14, NSFontWeightRegular);
    _detail.preferredMaxLayoutWidth = 338;
    _progress = [NSProgressIndicator new];
    _progress.style = NSProgressIndicatorStyleBar;
    _progress.maxValue = 1;
    _amount = label(12, NSFontWeightRegular);
    _percent = label(12, NSFontWeightMedium);
    _amount.textColor = _percent.textColor = NSColor.secondaryLabelColor;
    NSStackView *numbers = [NSStackView stackViewWithViews:@[_amount, [NSView new], _percent]];
    _preference = [NSButton checkboxWithTitle:@"Open at Login" target:self action:@selector(login:)];
    _retry = [NSButton buttonWithTitle:@"Retry now" target:self action:@selector(retry:)];
    _action = [NSButton buttonWithTitle:@"Pause" target:self action:@selector(action:)];
    NSButton *background = [NSButton buttonWithTitle:@"Run in background" target:self action:@selector(hide:)];
    background.keyEquivalent = @"\r";
    NSStackView *footer = [NSStackView stackViewWithViews:@[[NSView new], _retry, _action, background]];
    NSStackView *stack = [NSStackView stackViewWithViews:@[hardware, _title, _detail, _progress,
                                                          numbers, _preference, footer]];
    stack.orientation = NSUserInterfaceLayoutOrientationVertical;
    stack.alignment = NSLayoutAttributeLeading;
    stack.spacing = 12;
    stack.translatesAutoresizingMaskIntoConstraints = NO;
    NSView *content = _window.contentView;
    [content addSubview:stack];
    [NSLayoutConstraint activateConstraints:@[
        [stack.leadingAnchor constraintEqualToAnchor:content.leadingAnchor constant:26],
        [stack.trailingAnchor constraintEqualToAnchor:content.trailingAnchor constant:-26],
        [stack.topAnchor constraintEqualToAnchor:content.topAnchor constant:22],
        [stack.bottomAnchor constraintLessThanOrEqualToAnchor:content.bottomAnchor constant:-20],
        [_progress.widthAnchor constraintEqualToAnchor:stack.widthAnchor],
        [_detail.widthAnchor constraintEqualToAnchor:stack.widthAnchor],
        [numbers.widthAnchor constraintEqualToAnchor:stack.widthAnchor],
        [footer.widthAnchor constraintEqualToAnchor:stack.widthAnchor],
    ]];
    [_window center];
}

- (void)update:(NSString *)state detail:(NSString *)detail done:(uint64_t)done total:(uint64_t)total {
    BOOL changed = ![state isEqual:_state];
    _state = state;
    BOOL preparing = [state isEqual:@"Preparing"];
    BOOL waiting = [state isEqual:@"Waiting for memory"];
    BOOL ready = [state isEqual:@"Ready"];
    BOOL connected = [state isEqual:@"Connected"];
    BOOL paused = [state isEqual:@"Paused"];
    BOOL checking = [state isEqual:@"Checking"];
    _title.stringValue = preparing ? @"Getting ready" : waiting ? state : ready ? @"BouBou is ready" :
        checking ? @"Checking this Mac" :
        [state isEqual:@"Standby"] ? @"BouBou is installed" : state;
    _detail.stringValue = connected ?
        [[detail componentsSeparatedByCharactersInSet:NSCharacterSet.controlCharacterSet]
         componentsJoinedByString:@" "] : ready ? @"You can reopen BouBou from the menu bar." :
        paused ? @"Your progress is saved." : detail.length ? detail : @"You can keep using your computer.";
    _progress.hidden = !(checking || preparing || [state isEqual:@"Connecting"]);
    _progress.indeterminate = !total;
    if (total) {
        _progress.doubleValue = (double)done / total;
        _amount.stringValue = [NSString stringWithFormat:@"%@ of %@",
            [NSByteCountFormatter stringFromByteCount:done countStyle:NSByteCountFormatterCountStyleFile],
            [NSByteCountFormatter stringFromByteCount:total countStyle:NSByteCountFormatterCountStyleFile]];
        _percent.stringValue = [NSString stringWithFormat:@"%.0f%%", 100. * done / total];
    } else {
        _amount.stringValue = _percent.stringValue = @"";
        if (!_progress.hidden) [_progress startAnimation:nil];
    }
    _preference.hidden = !_started;
    _retry.hidden = !(waiting || [state isEqual:@"Game files needed"]);
    _action.hidden = !(waiting || paused || [state isEqual:@"Needs attention"] || !_started);
    _action.title = !_started ? @"Quit" : paused ? @"Resume" : waiting ? @"Pause" : @"Retry";
    [self menuNeedsUpdate:_icon.menu];
    // At login nobody sees the window.
    if (changed && (_window.visible || ![state isEqual:@"Standby"])) {
        NSAccessibilityPostNotificationWithUserInfo(_window, NSAccessibilityAnnouncementRequestedNotification,
            @{NSAccessibilityAnnouncementKey: _title.stringValue,
              NSAccessibilityPriorityKey: @(NSAccessibilityPriorityMedium)});
    }
    if (_initial && (ready || connected)) {
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
            if (self->_initial && [self->_state isEqual:state]) [self hide:nil];
        });
    }
    if ([state isEqual:@"Removed"]) {
        if (SMAppService.mainAppService.status == SMAppServiceStatusEnabled)
            [SMAppService.mainAppService unregisterAndReturnError:nil];
        [NSUserDefaults.standardUserDefaults removeObjectForKey:@"Paused"];
        [NSApp terminate:nil];
    }
}

- (void)menuNeedsUpdate:(NSMenu *)menu {
    BOOL connected = [_state isEqual:@"Connected"];
    BOOL listening = [self showActivity:menu];
    BOOL ready = connected || [_state isEqual:@"Ready"] || (listening &&
        ![_state isEqual:@"Needs attention"] && ![_state isEqual:@"Paused"]);
    NSMutableParagraphStyle *style = [NSMutableParagraphStyle new];
    style.tabStops = @[[[NSTextTab alloc] initWithTextAlignment:NSTextAlignmentRight location:219 options:@{}]];
    NSMutableAttributedString *title = [[NSMutableAttributedString alloc]
        initWithString:[NSString stringWithFormat:@"BouBou\t● %@", ready ? @"Ready" : _state]
        attributes:@{NSParagraphStyleAttributeName:style, NSFontAttributeName:[NSFont boldSystemFontOfSize:13],
                     NSForegroundColorAttributeName:NSColor.labelColor}];
    [title addAttribute:NSForegroundColorAttributeName value:ready ? NSColor.systemGreenColor :
        NSColor.secondaryLabelColor range:NSMakeRange(7, 1)];
    _header.attributedTitle = title;
    _show.title = ready ? @"Show status" : @"Show setup";
    SMAppServiceStatus status = SMAppService.mainAppService.status;
    _login.hidden = !_started;
    _login.title = _preference.title = status == SMAppServiceStatusRequiresApproval ?
        @"Open Login Items…" : @"Open at Login";
    _login.state = _preference.state = status == SMAppServiceStatusEnabled ? NSControlStateValueOn : NSControlStateValueOff;
    _remove.hidden = ![self canRemove];
}

- (void)menuWillOpen:(NSMenu *)menu {
    [_refresh invalidate];
    _refresh = [NSTimer timerWithTimeInterval:0.5 repeats:YES block:^(NSTimer *timer) {
        [self showActivity:menu];
    }];
    // The default mode does not run while a menu is open.
    [NSRunLoop.mainRunLoop addTimer:_refresh forMode:NSRunLoopCommonModes];
}

- (void)menuDidClose:(NSMenu *)menu {
    [_refresh invalidate];
    _refresh = nil;
}

- (BOOL)showActivity:(NSMenu *)menu {
    NSMutableArray<BouRow *> *rows = [NSMutableArray new];
    BOOL listening = bou_activity((__bridge void *)rows, addRow);
    // Keep the target under the pointer until the person leaves its submenu.
    if (_refresh && menu.highlightedItem.submenu) return listening;
    // Keep surviving rows in place while their progress changes.
    for (NSMenuItem *entry in [_activity copy]) {
        if ([rows containsObject:entry.representedObject]) continue;
        [menu removeItem:entry];
        [_activity removeObject:entry];
    }
    NSInteger first = [menu indexOfItem:_header] + 1;
    for (NSUInteger i = 0; i < rows.count; i++) {
        BouRow *current = i < _activity.count ? _activity[i].representedObject : nil;
        if ([rows[i] isEqual:current]) {
            _activity[i].title = current.text = rows[i].text;
            continue;
        }
        NSMenuItem *entry = [menu insertItemWithTitle:rows[i].text action:nil keyEquivalent:@"" atIndex:first + i];
        entry.representedObject = rows[i];
        entry.submenu = [self choices:rows[i]];
        [_activity insertObject:entry atIndex:i];
    }
    while (_activity.count > rows.count) {
        [menu removeItem:_activity.lastObject];
        [_activity removeLastObject];
    }
    return listening;
}

- (NSMenu *)choices:(BouRow *)row {
    if (!row.action) return nil;
    NSMenu *choices = [NSMenu new];
    NSMenuItem *primary = item(choices, row.action == 'a' ? @"Download…" :
        row.action == 'p' ? @"Pause Download" : @"Resume Download", @selector(control:));
    primary.tag = row.action;
    NSMenuItem *cancel = item(choices, @"Cancel Download…", @selector(control:));
    cancel.tag = 'c';
    primary.representedObject = cancel.representedObject = row;
    return choices;
}

// The token was issued with the row. If the request has moved on, the host refuses it.
- (void)control:(NSMenuItem *)sender {
    BouRow *row = sender.representedObject;
    unsigned char action = sender.tag;
    if (action == 'a' || action == 'c') {
        BOOL approve = action == 'a';
        NSAlert *alert = [NSAlert new];
        alert.messageText = approve ? @"Download files for this app?" : @"Cancel this download?";
        alert.informativeText = row.text;
        [alert addButtonWithTitle:approve ? @"Download" : @"Cancel Download"];
        [alert addButtonWithTitle:approve ? @"Don’t Download" : @"Don’t Cancel"].keyEquivalent = @"\033";
        [NSApp activate];
        NSModalResponse answer = [alert runModal];
        if (approve && answer == NSAlertSecondButtonReturn) action = 'c';
        else if (answer != NSAlertFirstButtonReturn) return;
    }
    bou_control(row.token, action);
    [self menuNeedsUpdate:_icon.menu];
}

- (BOOL)canRemove {
    if (!_started || !([_state isEqual:@"Ready"] || [_state isEqual:@"Standby"] ||
        [_state isEqual:@"Game files needed"] || [_state isEqual:@"Needs attention"])) return NO;
    for (NSString *entry in [NSFileManager.defaultManager contentsOfDirectoryAtPath:downloads().path error:nil]) {
        if (![entry isEqual:@"install.lock"]) return YES;
    }
    return NO;
}

- (void)action:(id)sender {
    if (!_started) { [NSApp terminate:nil]; return; }
    BOOL pause = [_state isEqual:@"Waiting for memory"];
    [NSUserDefaults.standardUserDefaults setBool:pause forKey:@"Paused"];
    bou_action(pause ? 'p' : 's');
}

- (void)retry:(id)sender {
    bou_action('s');
}

- (void)login:(id)sender {
    SMAppService *service = SMAppService.mainAppService;
    NSError *error = nil;
    if (service.status == SMAppServiceStatusRequiresApproval) [SMAppService openSystemSettingsLoginItems];
    else if (service.status == SMAppServiceStatusEnabled) [service unregisterAndReturnError:&error];
    else [service registerAndReturnError:&error];
    [self menuNeedsUpdate:_icon.menu];
    if (error) [[NSAlert alertWithError:error] runModal];
}

- (void)reveal:(id)sender {
    _initial = NO;
    if ([_state isEqual:@"Standby"]) bou_action('s');
    [self menuNeedsUpdate:_icon.menu];
    [NSApp activate];
    [_window makeKeyAndOrderFront:nil];
}

- (BOOL)applicationShouldHandleReopen:(NSApplication *)sender hasVisibleWindows:(BOOL)visible {
    [self reveal:nil];
    return NO;
}

- (void)hide:(id)sender {
    _initial = NO;
    [_window orderOut:nil];
}

- (void)reports:(id)sender {
    NSURL *reports = [dataFolder() URLByAppendingPathComponent:@"reports"];
    [NSFileManager.defaultManager createDirectoryAtURL:reports withIntermediateDirectories:YES attributes:nil error:nil];
    [NSWorkspace.sharedWorkspace openURL:reports];
}

- (void)licenses:(id)sender {
    [NSWorkspace.sharedWorkspace openURL:[NSBundle.mainBundle.resourceURL URLByAppendingPathComponent:@"licenses"]];
}

- (void)updates:(id)sender {
    NSAlert *alert = [NSAlert new];
    alert.messageText = [_state isEqual:@"Ready"] ? @"The Mac update channel is not open yet." :
        @"Check for updates when BouBou is idle.";
    alert.informativeText = [@"BouBou " stringByAppendingString:[NSBundle.mainBundle objectForInfoDictionaryKey:@"BouBouVersion"]];
    [alert runModal];
}

- (void)remove:(id)sender {
    if (![self canRemove]) return;
    // Count the current installation, including optional files and resumable downloads.
    NSURL *root = downloads();
    int64_t bytes = 0;
    for (NSURL *file in [NSFileManager.defaultManager enumeratorAtURL:root
         includingPropertiesForKeys:@[NSURLIsRegularFileKey, NSURLFileSizeKey] options:0 errorHandler:nil]) {
        NSDictionary *info = [file resourceValuesForKeys:@[NSURLIsRegularFileKey, NSURLFileSizeKey] error:nil];
        if ([info[NSURLIsRegularFileKey] boolValue]) bytes += [info[NSURLFileSizeKey] longLongValue];
    }
    NSAlert *alert = [NSAlert new];
    alert.messageText = [NSString stringWithFormat:@"Remove %@ of downloaded files from this Mac?",
        [NSByteCountFormatter stringFromByteCount:bytes countStyle:NSByteCountFormatterCountStyleFile]];
    alert.informativeText = @"BouBou will quit. Your saves and personal voices stay in place. To uninstall, move BouBou to the Trash.";
    [alert addButtonWithTitle:@"Cancel"];
    [alert addButtonWithTitle:@"Remove downloaded files"];
    if ([alert runModal] == NSAlertSecondButtonReturn && (![self canRemove] || !bou_remove())) {
        NSAlert *busy = [NSAlert new];
        busy.messageText = @"BouBou is busy. Try again after other apps finish.";
        [busy runModal];
    }
}

- (void)applicationWillTerminate:(NSNotification *)notification {
    bou_action('q');
}
@end

void bou_update(const char *state, const char *detail, uint64_t done, uint64_t total) {
    @autoreleasepool {
        NSString *label = [NSString stringWithUTF8String:state];
        NSString *text = [NSString stringWithUTF8String:detail];
        dispatch_async(dispatch_get_main_queue(), ^{
            [(BouBou *)NSApp.delegate update:label detail:text done:done total:total];
        });
    }
}

void bou_run(void) {
    @autoreleasepool {
        // CLI diagnostics can include conversation text. The desktop never forwards it to Console.
        freopen("/dev/null", "w", stdout);
        freopen("/dev/null", "w", stderr);
        NSApplication *application = NSApplication.sharedApplication;
        BouBou *delegate = [BouBou new];
        application.delegate = delegate;
        [application run];
        application.delegate = nil;
    }
}
