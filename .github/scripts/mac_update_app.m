// The tiny app of check_mac_updates.py. It updates itself with Sparkle and answers every question
// without a user. SIGUSR1 asks it to check for an update. It writes what happens to events.jsonl.
#import <AppKit/AppKit.h>
#import <Sparkle/Sparkle.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <sys/file.h>

static NSString *inState(NSString *name) {
    NSString *state = [NSBundle.mainBundle objectForInfoDictionaryKey:@"ProofState"];
    return [state stringByAppendingPathComponent:name];
}

static void report(NSString *event, NSDictionary *details) {
    NSMutableDictionary *line = [@{
        @"event": event,
        @"pid": @(getpid()),
        @"version": [NSBundle.mainBundle objectForInfoDictionaryKey:@"CFBundleVersion"],
    } mutableCopy];
    [line addEntriesFromDictionary:details];
    NSMutableData *data = [[NSJSONSerialization dataWithJSONObject:line options:0 error:nil] mutableCopy];
    [data appendBytes:"\n" length:1];
    int file = open(inState(@"events.jsonl").fileSystemRepresentation, O_WRONLY | O_APPEND | O_CREAT | O_CLOEXEC, 0600);
    if (file < 0 || write(file, data.bytes, data.length) != (ssize_t)data.length) abort();
    close(file);
}

@interface Proof : NSObject <NSApplicationDelegate, SPUUpdaterDelegate, SPUUserDriver>
@property SPUUpdater *updater;
@property dispatch_source_t request;
// Set while a staged update waits for the switch.
@property (copy) void (^answer)(SPUUserUpdateChoice);
// A connected app holds this file lock. The script holds it to stand for a connection.
@property int connection;
@end

@implementation Proof

- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    self.connection = open(inState(@"connection.lock").fileSystemRepresentation, O_RDWR | O_CREAT | O_CLOEXEC, 0600);
    if (self.connection < 0) abort();
    NSBundle *bundle = NSBundle.mainBundle;
    self.updater = [[SPUUpdater alloc] initWithHostBundle:bundle applicationBundle:bundle userDriver:self delegate:self];
    NSError *error = nil;
    if (![self.updater startUpdater:&error]) {
        report(@"no updater", @{@"reason": error.localizedDescription});
        exit(1);
    }
    signal(SIGUSR1, SIG_IGN);
    self.request = dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL, SIGUSR1, 0, dispatch_get_main_queue());
    dispatch_source_set_event_handler(self.request, ^{ [self check]; });
    dispatch_resume(self.request);
    // Sparkle finishes its own start in the main queue first.
    dispatch_async(dispatch_get_main_queue(), ^{
        NSString *settings = [NSString stringWithContentsOfFile:inState(@"data/settings.json")
                                                       encoding:NSUTF8StringEncoding error:nil];
        report(@"ready", @{@"settings": settings ?: @""});
    });
}

// Runs the block once no app is connected, and keeps others from connecting until this app ends or unlocks.
- (void)whenIdleBefore:(NSString *)stage run:(void (^)(void))block {
    if (flock(self.connection, LOCK_EX | LOCK_NB) == 0) {
        block();
        return;
    }
    report(@"waiting", @{@"before": stage});
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
        while (flock(self.connection, LOCK_EX) != 0) {
            if (errno != EINTR) abort();
        }
        dispatch_async(dispatch_get_main_queue(), block);
    });
}

- (void)check {
    // Without this, Sparkle asks for an administrator password.
    NSString *app = NSBundle.mainBundle.bundlePath;
    NSFileManager *files = NSFileManager.defaultManager;
    if (![files isWritableFileAtPath:app] || ![files isWritableFileAtPath:app.stringByDeletingLastPathComponent]) {
        report(@"not writable", @{});
        return;
    }
    [self whenIdleBefore:@"check" run:^{
        flock(self.connection, LOCK_UN);
        [self.updater checkForUpdates];
    }];
}

#pragma mark SPUUpdaterDelegate

- (void)updater:(SPUUpdater *)updater didFinishUpdateCycleForUpdateCheck:(SPUUpdateCheck)check error:(NSError *)error {
    self.answer = nil;
    NSMutableArray *codes = [NSMutableArray array];
    NSMutableArray *reasons = [NSMutableArray array];
    for (; error != nil; error = error.userInfo[NSUnderlyingErrorKey]) {
        if ([error.domain isEqualToString:SUSparkleErrorDomain]) [codes addObject:@(error.code)];
        [reasons addObject:error.localizedDescription];
    }
    report(@"ended", @{@"codes": codes, @"reasons": reasons});
}

#pragma mark SPUUserDriver

- (void)showUpdatePermissionRequest:(SPUUpdatePermissionRequest *)request reply:(void (^)(SUUpdatePermissionResponse *))reply {
    reply([[SUUpdatePermissionResponse alloc] initWithAutomaticUpdateChecks:NO sendSystemProfile:NO]);
}

- (void)showUpdateFoundWithAppcastItem:(SUAppcastItem *)item state:(SPUUserUpdateState *)state reply:(void (^)(SPUUserUpdateChoice))reply {
    report(@"found", @{@"offer": item.versionString});
    reply(SPUUserUpdateChoiceInstall);
}

- (void)showReadyToInstallAndRelaunch:(void (^)(SPUUserUpdateChoice))reply {
    self.answer = reply;
    if ([NSFileManager.defaultManager fileExistsAtPath:inState(@"drop-when-connected")]) {
        if (flock(self.connection, LOCK_EX | LOCK_NB) != 0) {
            report(@"dropped", @{});
            reply(SPUUserUpdateChoiceSkip);
            return;
        }
    }
    [self whenIdleBefore:@"switch" run:^{
        if (self.answer == nil) {  // The update ended while it waited.
            flock(self.connection, LOCK_UN);
            return;
        }
        report(@"installing", @{});
        self.answer(SPUUserUpdateChoiceInstall);
    }];
}

- (void)showUpdateNotFoundWithError:(NSError *)error acknowledgement:(void (^)(void))acknowledgement {
    acknowledgement();
}

- (void)showUpdaterError:(NSError *)error acknowledgement:(void (^)(void))acknowledgement {
    acknowledgement();
}

- (void)showUpdateInstalledAndRelaunched:(BOOL)relaunched acknowledgement:(void (^)(void))acknowledgement {
    acknowledgement();
}

- (void)showUserInitiatedUpdateCheckWithCancellation:(void (^)(void))cancellation {}
- (void)showUpdateReleaseNotesWithDownloadData:(SPUDownloadData *)data {}
- (void)showUpdateReleaseNotesFailedToDownloadWithError:(NSError *)error {}
- (void)showDownloadInitiatedWithCancellation:(void (^)(void))cancellation {}
- (void)showDownloadDidReceiveExpectedContentLength:(uint64_t)length {}
- (void)showDownloadDidReceiveDataOfLength:(uint64_t)length {}
- (void)showDownloadDidStartExtractingUpdate {}
- (void)showExtractionReceivedProgress:(double)progress {}
- (void)showInstallingUpdateWithApplicationTerminated:(BOOL)terminated retryTerminatingApplication:(void (^)(void))retry {}
- (void)dismissUpdateInstallation {}

@end

int main(void) {
    @autoreleasepool {
        if ([[NSBundle.mainBundle objectForInfoDictionaryKey:@"ProofNeverStarts"] boolValue]) {
            report(@"stopped before ready", @{});
            return 1;
        }
        static Proof *proof;  // The app does not retain its delegate.
        proof = [Proof new];
        NSApplication *app = NSApplication.sharedApplication;
        app.delegate = proof;
        [app run];
    }
    return 0;
}
