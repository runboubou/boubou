// Actual output device, silent mono PCM. Never open the microphone in CI.
#include "audio/playback.m"
#include "audio/input.m"

static void require(BOOL pass, const char *message) {
    if (!pass) {
        fprintf(stderr, "Native audio regression: %s\n", message);
        exit(1);
    }
}

static void checkLauncherIdentity(void) {
    NSString *name = @"example.game";
    NSData *code = [NSMutableData dataWithLength:20];
    const char *pin = [code base64EncodedStringWithOptions:0].UTF8String;
    NSDictionary *launcher = @{(__bridge NSString *)kSecCodeInfoUnique: code};
    require(signedIdentity(launcher, name, "Game", pin), "rejected pinned launcher");
    require(!signedIdentity(launcher, name, "Game", NULL), "accepted unpinned launcher");
    require(!signedIdentity(launcher, name, "Game", "other"), "accepted changed launcher");
    require(!signedIdentity(launcher, name, NULL, pin), "accepted launcher as a shared app");
    NSDictionary *bundle = @{(__bridge NSString *)kSecCodeInfoIdentifier: name,
        (__bridge NSString *)kSecCodeInfoPList: @{@"CFBundleIdentifier": name, @"BouBouGameLink": @YES}};
    require(signedIdentity(bundle, name, NULL, NULL), "rejected shared app");
    require(!signedIdentity(bundle, @"other", "Game", pin), "accepted another signed bundle");
}

static void checkGameWindow(void) {
    NSDictionary *normal = @{(__bridge NSString *)kCGWindowLayer: @0, (__bridge NSString *)kCGWindowOwnerPID: @42};
    CGRect display = CGDisplayBounds(CGMainDisplayID());
    NSMutableDictionary *game = [@{(__bridge NSString *)kCGWindowLayer: @(NSMainMenuWindowLevel + 1),
        (__bridge NSString *)kCGWindowOwnerPID: @7, (__bridge NSString *)kCGWindowAlpha: @1,
        (__bridge NSString *)kCGWindowBounds: CFBridgingRelease(CGRectCreateDictionaryRepresentation(display))} mutableCopy];
    NSArray *windows = @[game, normal];
    require(ownsWindow(windows, 7), "ignored a fullscreen GLFW game");
    require(!ownsWindow(windows, 42), "accepted the window behind a fullscreen game");
    game[(__bridge NSString *)kCGWindowAlpha] = @0;
    require(!ownsWindow(windows, 7), "accepted a transparent window");
    game[(__bridge NSString *)kCGWindowAlpha] = @1;
    game[(__bridge NSString *)kCGWindowBounds] = CFBridgingRelease(CGRectCreateDictionaryRepresentation(CGRectInset(display, 1, 1)));
    require(!ownsWindow(windows, 7) && ownsWindow(windows, 42), "a status window displaced the normal window");
}

static void waitFor(double seconds) {
    [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:seconds]];
}

// Feed the callback directly. The third packet starts after release
// when a 40 ms gap separates it from the first two 20 ms packets.
static void releaseAfterGap(bool gap, size_t limit) {
    BouCapture *mic = [BouCapture new];
    mic->stopping = true; // No live queue to re-enqueue on.
    mic->limit = limit;
    mic->samples = calloc(mic->limit, sizeof(int16_t));
    mic->began = mach_absolute_time() - [AVAudioTime hostTimeForSeconds:0.1];
    mic->deadline = mic->began + [AVAudioTime hostTimeForSeconds:0.06];
    require(!confirmDown(mic, mic->deadline - 1), "ended capture early");
    require(confirmDown(mic, mic->deadline), "missed exact deadline");
    require(confirmDown(mic, mach_absolute_time()) && mic->through == mic->deadline, "extended capture");
    for (int i = 0; i < 3; i++) {
        bool late = gap && i == 2;
        int16_t data[320];
        for (int j = 0; j < 320; j++) data[j] = late ? 2 : 1;
        AudioQueueBuffer buffer = { sizeof data, data, sizeof data };
        AudioTimeStamp stamp = { .mFlags = kAudioTimeStampHostTimeValid,
            .mHostTime = mic->began + [AVAudioTime hostTimeForSeconds:late ? 0.08 : 0.02 * i] };
        capture((__bridge void *)mic, NULL, &buffer, &stamp, 0, NULL);
        if (i != 1) continue;
        // Poll during the second packet. The half sample absorbs clock rounding.
        confirmDown(mic, mic->began + [AVAudioTime hostTimeForSeconds:480.5 / 16000]);
        require(bou_mic_peek((__bridge void *)mic, 480) == mic->samples, "missing held speech");
        require(!bou_mic_peek((__bridge void *)mic, 481), "previewed unconfirmed speech");
        confirmDown(mic, mic->deadline);
    }
    const int16_t *output;
    size_t count = heldSamples(mic, &output);
    require(!mic->failed && count > 0 && (gap || count == limit), "lost a continuous hold");
    require(output == mic->samples && (count < 480) == gap, "a late gap must shorten the previewed clip");
    for (size_t i = 0; i < count; i++) require(output[i] == 1, "captured post-release speech");
    require(mic->packet != 0, "missing capture progress");
    mic->packet -= [AVAudioTime hostTimeForSeconds:0.3];
    require(!receiving(mic), "stalled input remained active");
}

int main(void) {
    @autoreleasepool {
        checkLauncherIdentity();
        checkGameWindow();
        releaseAfterGap(false, 960);
        releaseAfterGap(true, 960);
        releaseAfterGap(false, 500); // The second packet crosses the cap. The third is too late.
        void *handle = bou_speaker_new();
        require(handle != NULL, "could not start the speaker");
        int16_t silence[480] = {0};
        for (int i = 0; i < 400; i++) {
            require(bou_speaker_play(handle, silence, 480) >= 0, "could not schedule a buffer");
        }
        waitFor(0.2);
        intptr_t pending = bou_speaker_pending(handle);
        require(pending > 0 && pending < 400 * 480, "no playback progress");
        BouSpeaker *speaker = (__bridge BouSpeaker *)handle;
        AVAudioFramePosition playing = playerTime(speaker);
        size_t unplayed = bou_speaker_clear(handle);
        fprintf(stderr, "NATIVE_UNPLAYED samples=%zu expected=%lld\n", unplayed, 400 * 480 - playing);
        require(playing > 0 && fabs((double)unplayed - (400 * 480 - playing)) < 2400,
                "a cancelled partial buffer was counted incorrectly");
        waitFor(0.1);
        require(bou_speaker_pending(handle) == 0, "obsolete completion crossed a stop");

        NSTimeInterval began = NSProcessInfo.processInfo.systemUptime;
        for (int i = 0; i < 5; i++) {
            require(bou_speaker_play(handle, silence, 480) >= 0, "next playback did not start");
        }
        waitFor(0.3);
        require(bou_speaker_pending(handle) == 0, "next playback did not finish");
        double expected = (NSProcessInfo.processInfo.systemUptime - began) * 24000 - 5 * 480;
        intptr_t gap = bou_speaker_play(handle, silence, 480);
        fprintf(stderr, "NATIVE_GAP missing_samples=%ld expected=%.0f\n", gap, expected);
        require(fabs(gap - expected) < 2400, "unexpected playback gap");

        // An interrupted graph cannot accept more speech. A new one recovers independently.
        [speaker->player pause];
        require(bou_speaker_play(handle, silence, 480) >= 0, "could not schedule old-route audio");
        [NSNotificationCenter.defaultCenter postNotificationName:AVAudioEngineConfigurationChangeNotification
                                                           object:speaker->engine];
        require(bou_speaker_pending(handle) < 0 && bou_speaker_play(handle, silence, 480) < 0,
                "played old speech on a replacement route");
        require(bou_speaker_clear(handle) >= 480, "unheard buffer lost on route change");
        bou_speaker_drop(handle);
        handle = bou_speaker_new();
        require(handle && bou_speaker_play(handle, silence, 480) >= 0, "replacement route failed");
        waitFor(0.3);
        speaker = (__bridge BouSpeaker *)handle;
        @synchronized (speaker) {
            require(speaker->completed == 480, "replacement playback failed");
        }
        // The device changes after playback but before the game polls the completion.
        [NSNotificationCenter.defaultCenter postNotificationName:AVAudioEngineConfigurationChangeNotification
                                                           object:speaker->engine];
        require(bou_speaker_pending(handle) < 0 && bou_speaker_clear(handle) == 0,
                "route loss counted a completed buffer as unheard");
        bou_speaker_drop(handle);
    }
}
