// Verify the actual foreground process. A folder name or a field in hello never grants input.
#import <AppKit/AppKit.h>
#import <AudioToolbox/AudioToolbox.h>
#import <AVFoundation/AVFoundation.h>
#import <CoreAudio/CoreAudio.h>
#import <IOKit/hidsystem/IOLLEvent.h>
#import <Security/Security.h>
#include <mach/mach_time.h>
#include <stdatomic.h>

static const AudioObjectPropertyAddress inputAddress = {
    kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain
};

static AudioDeviceID defaultInput(void) {
    AudioDeviceID device;
    UInt32 size = sizeof device;
    return AudioObjectGetPropertyData(kAudioObjectSystemObject, &inputAddress, 0, NULL, &size, &device) == noErr
        ? device : kAudioObjectUnknown;
}

static NSDictionary *signature(NSRunningApplication *app) {
    NSDictionary *attributes = @{(__bridge NSString *)kSecGuestAttributePid: @(app.processIdentifier)};
    SecCodeRef code;
    if (SecCodeCopyGuestWithAttributes(NULL, (__bridge CFDictionaryRef)attributes, 0, &code) != errSecSuccess) return nil;
    CFDictionaryRef info = NULL;
    if (SecCodeCheckValidity(code, kSecCSDefaultFlags, NULL) == errSecSuccess) {
        SecCodeCopySigningInformation(code, kSecCSDefaultFlags, &info);
    }
    CFRelease(code);
    return CFBridgingRelease(info);
}

static bool signedIdentity(NSDictionary *info, NSString *identifier, const char *program, const char *pin) {
    NSDictionary *plist = info[(__bridge NSString *)kSecCodeInfoPList];
    if (plist) {
        return [info[(__bridge NSString *)kSecCodeInfoIdentifier] isEqual:identifier] &&
            [plist[@"CFBundleIdentifier"] isEqual:identifier] &&
            (program || plist[@"BouBouGameLink"] == (__bridge id)kCFBooleanTrue);
    }
    // Some shipped launchers sign only the executable. Require the exact
    // code directory verified for this game, never just its bundle name.
    NSData *hash = info[(__bridge NSString *)kSecCodeInfoUnique];
    return program && pin && hash.length == 20 &&
        [[hash base64EncodedStringWithOptions:0] isEqual:[NSString stringWithUTF8String:pin]];
}

static bool verified(NSRunningApplication *app, NSString *identifier, const char *program, const char *pin) {
    if (!app || app.terminated || ![app.bundleIdentifier isEqual:identifier]) return false;
    // Only cache this running instance. NSRunningApplication equality distinguishes a reused PID.
    static NSRunningApplication *last;
    static NSDictionary *signedInfo;
    NSDictionary *info;
    @synchronized (NSRunningApplication.class) {
        if (![app isEqual:last]) {
            last = app;
            signedInfo = signature(app);
        }
        info = signedInfo;
    }
    NSURL *image = info[(__bridge NSString *)kSecCodeInfoMainExecutable];
    char resolved[PATH_MAX];
    if (![image.path isEqual:app.executableURL.path] ||
        !realpath(image.fileSystemRepresentation, resolved) || strcmp(image.fileSystemRepresentation, resolved) ||
        !signedIdentity(info, identifier, program, pin)) return false;
    if (!program) return true;
    NSString *suffix = [@"/" stringByAppendingString:[NSString stringWithUTF8String:program]];
    return [image.path hasSuffix:suffix];
}

// Even a short interruption between two polls invalidates the entire hold.
static _Atomic uint32_t changes;

static bool observeChanges(void) {
    static dispatch_once_t once;
    static bool listening;
    dispatch_once(&once, ^{
        NSNotificationCenter *workspace = NSWorkspace.sharedWorkspace.notificationCenter;
        for (NSString *name in @[NSWorkspaceDidDeactivateApplicationNotification, NSWorkspaceWillSleepNotification,
                                NSWorkspaceScreensDidSleepNotification, NSWorkspaceSessionDidResignActiveNotification]) {
            [workspace addObserverForName:name object:nil queue:nil usingBlock:^(NSNotification *__unused note) { changes++; }];
        }
        [NSDistributedNotificationCenter.defaultCenter addObserverForName:@"com.apple.screenIsLocked"
            object:nil queue:nil usingBlock:^(NSNotification *__unused note) { changes++; }];
        AudioObjectPropertyListenerBlock changed =
            ^(UInt32 __unused count, const AudioObjectPropertyAddress *__unused addresses) { changes++; };
        AudioObjectPropertyAddress outputAddress = inputAddress;
        outputAddress.mSelector = kAudioHardwarePropertyDefaultOutputDevice;
        dispatch_queue_t events = dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0);
        listening = AudioObjectAddPropertyListenerBlock(kAudioObjectSystemObject, &inputAddress, events, changed) == noErr &&
            AudioObjectAddPropertyListenerBlock(kAudioObjectSystemObject, &outputAddress, events, changed) == noErr;
    });
    return listening;
}

// GLFW places fullscreen games just above the menu. Ordinary status
// windows use this level too, so check window alpha and exact display bounds.
static bool fullscreen(NSDictionary *window) {
    NSDictionary *bounds = window[(__bridge NSString *)kCGWindowBounds];
    CGRect frame;
    if (!bounds || !CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)bounds, &frame) ||
        [window[(__bridge NSString *)kCGWindowAlpha] doubleValue] != 1) return false;
    CGDirectDisplayID display;
    uint32_t count;
    return CGGetDisplaysWithRect(frame, 1, &display, &count) == kCGErrorSuccess &&
        count == 1 && CGRectEqualToRect(frame, CGDisplayBounds(display));
}

// AppKit's activation snapshot can lag while its main loop is busy. Require the
// Window Server to agree. No window names or images.
static bool ownsWindow(NSArray *windows, pid_t process) {
    for (NSDictionary *window in windows) {
        int layer = [window[(__bridge NSString *)kCGWindowLayer] intValue];
        if (layer == NSNormalWindowLevel || (layer == NSMainMenuWindowLevel + 1 && fullscreen(window)))
            return [window[(__bridge NSString *)kCGWindowOwnerPID] intValue] == process;
    }
    return false;
}

static bool verifiedWindow(NSRunningApplication *app, NSString *identifier, const char *program, const char *pin) {
    if (!app.active || !verified(app, identifier, program, pin)) return false;
    NSArray *windows = CFBridgingRelease(CGWindowListCopyWindowInfo(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
    return ownsWindow(windows, app.processIdentifier);
}

bool bou_input_available(const char *bundle, const char *program, const char *pin) {
    @autoreleasepool {
        if (!observeChanges() || defaultInput() == kAudioObjectUnknown) return false;
        AVAuthorizationStatus access = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
        if (access == AVAuthorizationStatusDenied || access == AVAuthorizationStatusRestricted) return false;
        NSString *id = [NSString stringWithUTF8String:bundle];
        NSArray *apps = [NSRunningApplication runningApplicationsWithBundleIdentifier:id];
        // AppKit can briefly omit a running game when another app exits.
        // Check the live foreground window before invalidating its grant.
        if (!apps.count) return verifiedWindow(NSWorkspace.sharedWorkspace.frontmostApplication, id, program, pin);
        for (NSRunningApplication *app in apps) {
            if (verified(app, id, program, pin)) return true;
        }
        return false;
    }
}

// Inspect only the named button, and only while the right process is in front.
uint64_t bou_button(const char *bundle, const char *program, const char *pin, int key, bool *down, uint64_t *instant) {
    @autoreleasepool {
        uint32_t generation = changes;
        NSRunningApplication *app = NSWorkspace.sharedWorkspace.frontmostApplication;
        if (!verifiedWindow(app, [NSString stringWithUTF8String:bundle], program, pin)) return 0;
        NSDictionary *session = CFBridgingRelease(CGSessionCopyCurrentDictionary());
        if (![session[(__bridge NSString *)kCGSessionOnConsoleKey] boolValue] ||
            [session[@"CGSSessionScreenIsLocked"] boolValue]) return 0;
        *instant = mach_absolute_time();
        // Quartz reports modifier presses as flags changes, not ordinary key-downs.
        const CGEventSourceStateID source = kCGEventSourceStateHIDSystemState;
        static const CGEventFlags modifiers[] = {
            NX_DEVICERCMDKEYMASK, NX_DEVICELCMDKEYMASK, NX_DEVICELSHIFTKEYMASK, 0,
            NX_DEVICELALTKEYMASK, NX_DEVICELCTLKEYMASK, NX_DEVICERSHIFTKEYMASK,
            NX_DEVICERALTKEYMASK, NX_DEVICERCTLKEYMASK
        };
        if (key < 0) *down = CGEventSourceButtonState(source, -key - 1);
        else if (key >= 54 && key <= 62 && modifiers[key - 54])
            *down = (CGEventSourceFlagsState(source) & modifiers[key - 54]) != 0;
        else *down = CGEventSourceKeyState(source, (CGKeyCode)key);
        if (generation != changes || !app.active) return 0;
        return ((uint64_t)generation << 32) | (uint32_t)app.processIdentifier;
    }
}

// Audio Queue converts the current input to mono 16 kHz PCM16. Opening a Bluetooth or
// sleeping device can take longer than a complete press. Never block the game loop on it.
@interface BouCapture : NSObject {
@public
    AudioQueueRef queue;
    dispatch_queue_t opening;
    AudioDeviceID device;
    uint32_t generation;
    int16_t *samples;
    size_t limit;
    uint64_t began, deadline;
    _Atomic size_t count;
    _Atomic uint64_t earliest, latest, through, packet;
    _Atomic bool failed, stopping;
}
@end

static bool stale(uint64_t now, uint64_t last) {
    return now > last && [AVAudioTime secondsForHostTime:now - last] > 0.25;
}

static void capture(void *context, AudioQueueRef queue, AudioQueueBufferRef buffer, const AudioTimeStamp *stamp,
                    UInt32 __unused packets, const AudioStreamPacketDescription *__unused descriptions) {
    BouCapture *mic = (__bridge BouCapture *)context;
    size_t count = buffer->mAudioDataByteSize / sizeof(int16_t);
    if (!count || mic->failed || mic->count == mic->limit) return;
    uint64_t now = mach_absolute_time();
    uint64_t last = mic->through;
    uint64_t offset = [AVAudioTime hostTimeForSeconds:(double)mic->count / 16000];
    if (mic->generation != changes || stale(now, last) ||
        !(stamp->mFlags & kAudioTimeStampHostTimeValid) || stamp->mHostTime <= offset ||
        buffer->mAudioDataByteSize % sizeof(int16_t)) {
        mic->failed = true;
        if (!mic->stopping) AudioQueueStop(queue, false);
        return;
    }
    // A dropout advances the device clock without adding PCM. Each
    // packet gives a possible time for sample zero. Intersect the safe
    // ranges so late packets can never fill a gap before key release.
    uint64_t origin = stamp->mHostTime - offset;
    if (!mic->count || origin < mic->earliest) mic->earliest = origin;
    if (origin > mic->latest) mic->latest = origin;
    // The last packet can straddle the cap. Keep its prefix and the earlier audio.
    count = MIN(count, mic->limit - mic->count);
    memcpy(mic->samples + mic->count, buffer->mAudioData, count * sizeof(int16_t));
    // Publish last. heldSamples can run during a capture.
    mic->count += count;
    mic->packet = now;
    if (mic->count < mic->limit && !mic->stopping &&
        AudioQueueEnqueueBuffer(queue, buffer, 0, NULL) != noErr && !mic->stopping) {
        mic->failed = true;
    }
}

static bool receiving(BouCapture *mic) {
    // Some drivers keep reporting a running queue after packets have stopped.
    if (!mic->packet || stale(mach_absolute_time(), mic->packet)) return false;
    UInt32 running = 0;
    UInt32 size = sizeof running;
    return AudioQueueGetProperty(mic->queue, kAudioQueueProperty_IsRunning, &running, &size) == noErr && running;
}

@implementation BouCapture
- (BOOL)start {
    AudioStreamBasicDescription format = {
        .mSampleRate = 16000, .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
        .mBitsPerChannel = 16, .mChannelsPerFrame = 1, .mBytesPerFrame = 2,
        .mFramesPerPacket = 1, .mBytesPerPacket = 2
    };
    if (AudioQueueNewInput(&format, capture, (__bridge void *)self, NULL, NULL, 0, &queue) != noErr) return NO;
    for (int i = 0; i < 4; i++) {
        AudioQueueBufferRef buffer;
        if (AudioQueueAllocateBuffer(queue, 320 * sizeof(int16_t), &buffer) != noErr ||
            AudioQueueEnqueueBuffer(queue, buffer, 0, NULL) != noErr) return NO;
    }
    if (stopping || generation != changes || device != defaultInput() ||
        AudioQueueStart(queue, NULL) != noErr) return NO;
    // A focus or device change can finish while Core Audio is opening.
    if (stopping || generation != changes || device != defaultInput() ||
        [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio] != AVAuthorizationStatusAuthorized) {
        AudioQueueStop(queue, false);
        return NO;
    }
    return YES;
}

- (void)close {
    if (queue) {
        if (AudioQueueStop(queue, true) != noErr) failed = true;
        if (AudioQueueDispose(queue, true) != noErr) failed = true;
    }
}

- (void)dealloc {
    free(samples);
}
@end

bool bou_mic_authorized(void) {
    @autoreleasepool {
        AVAuthorizationStatus access = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
        if (access == AVAuthorizationStatusNotDetermined && [NSBundle.mainBundle objectForInfoDictionaryKey:@"NSMicrophoneUsageDescription"]) {
            // Resolving the dialog does not authorize this old press. Wait for a new one.
            [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(BOOL __unused granted) {}];
        }
        return access == AVAuthorizationStatusAuthorized;
    }
}

void *bou_mic_new(size_t limit, uint64_t owner, uint64_t pressed) {
    @autoreleasepool {
        if ([AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio] != AVAuthorizationStatusAuthorized) return NULL;
        BouCapture *mic = [BouCapture new];
        mic->began = mic->through = mach_absolute_time();
        mic->deadline = pressed + [AVAudioTime hostTimeForSeconds:(double)limit / 16000];
        mic->device = defaultInput();
        mic->generation = owner >> 32;
        if (mic->generation != changes || mic->device == kAudioObjectUnknown) return NULL;
        mic->limit = limit;
        mic->samples = calloc(limit, sizeof(int16_t));
        if (!mic->samples) return NULL;
        mic->opening = dispatch_queue_create("ai.entropy.boubou.mic", DISPATCH_QUEUE_SERIAL);
        dispatch_async(mic->opening, ^{
            if (![mic start]) mic->failed = true;
        });
        return (__bridge_retained void *)mic;
    }
}

// Called only for confirmed down observations. A late poll cannot extend the press.
static bool confirmDown(BouCapture *mic, uint64_t instant) {
    mic->through = MIN(instant, mic->deadline);
    return instant >= mic->deadline;
}

int bou_mic_poll(void *handle, uint64_t instant) {
    @autoreleasepool {
        BouCapture *mic = (__bridge BouCapture *)handle;
        if (mic->failed || mic->generation != changes || mic->device != defaultInput() ||
            [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio] != AVAuthorizationStatusAuthorized) return -1;
        bool limit = confirmDown(mic, instant);
        if (!mic->packet) return limit ? -1 : 0;
        if (!receiving(mic)) return -1;
        return limit ? 2 : 1;
    }
}

// Points into the append-only buffer. Load the count first and each bound once. A packet
// arriving meanwhile can then only narrow the range, never expose unpublished samples.
static size_t heldSamples(BouCapture *mic, const int16_t **held) {
    size_t count = mic->count;
    uint64_t earliest = mic->earliest, latest = mic->latest, through = mic->through;
    if (through <= latest) return 0;
    size_t elapsed = [AVAudioTime secondsForHostTime:through - latest] * 16000;
    size_t start = earliest < mic->began ?
        (size_t)ceil([AVAudioTime secondsForHostTime:mic->began - earliest] * 16000) : 0;
    size_t end = MIN(elapsed, count);
    if (start >= end) return 0;
    *held = mic->samples + start;
    return end - start;
}

// Call only after bou_mic_poll returns 1 for the same observation. Returns the first `needed`
// held samples, valid until bou_mic_end, or NULL if fewer are confirmed. A later packet can
// still move either bound, so the final clip may not start with them.
const int16_t *bou_mic_peek(void *handle, size_t needed) {
    @autoreleasepool {
        const int16_t *held = NULL;
        return heldSamples((__bridge BouCapture *)handle, &held) >= needed ? held : NULL;
    }
}

// Consumes one retained handle. Discarded holds never return samples, even if startup finishes late.
size_t bou_mic_end(void *handle, int16_t *output) {
    @autoreleasepool {
        // The borrowed sample pointer must survive the copy below.
        NS_VALID_UNTIL_END_OF_SCOPE BouCapture *mic = CFBridgingRelease(handle);
        mic->stopping = true;
        if (!output || mic->failed || !receiving(mic)) {
            mic->failed = true;
            dispatch_async(mic->opening, ^{ [mic close]; });
            return 0;
        }
        dispatch_sync(mic->opening, ^{ [mic close]; });
        if (mic->failed || mic->generation != changes || mic->device != defaultInput() ||
            [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio] != AVAuthorizationStatusAuthorized) return 0;
        const int16_t *held;
        size_t count = heldSamples(mic, &held);
        if (count) memcpy(output, held, count * sizeof(int16_t));
        return count;
    }
}
