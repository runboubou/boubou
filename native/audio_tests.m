// Exercise cancellation, gap reports and graph recovery with silence and synthetic capture.
// The output device is real; no input node or microphone is opened.
#define main boubouAudioEntry
#include "audio.m"
#undef main

static void require(AudioHost *host, BOOL condition, const char *message) {
    if (!condition) {
        fprintf(stderr, "Native audio regression: %s (%s)\n", message, host.failure.UTF8String ?: "no native error");
        [host stop];
        exit(1);
    }
}

@interface OutputHost : AudioHost
@property NSUInteger starts;
@end

@implementation OutputHost
- (BOOL)start:(NSError **)error {
    self.starts++;
    if (self.starts == 2) {
        *error = audioError(@"Route temporarily unavailable");
        return NO;
    }
    [self.engine attachNode:self.player];
    [self.engine connect:self.player to:self.engine.mainMixerNode format:self.playFormat];
    if (![self.engine startAndReturnError:error]) return NO;
    [self startVoiceDetectionOnDevice:kAudioObjectUnknown];
    [self activateGraph];
    return YES;
}
@end

static void checkRecovery(OutputHost *host, NSData *payload) {
    NSError *error = nil;
    require(host, [host captureFlags] == SPEECH_UNAVAILABLE, "automatic capture did not select fallback without system VAD");
    [host.player pause]; // Keep the entire old-route queue pending until the notification.
    for (int i = 0; i < 400; i++) {
        require(host, [host playback:payload error:&error], "could not queue old-route playback");
    }
    AVAudioEngine *oldEngine = host.engine;
    NSUInteger discarded = host.queuedSamples;
    uint8_t bytes[649] = {0};
    bytes[8] = [host captureFlags];
    NSData *capture = [NSData dataWithBytes:bytes length:sizeof bytes];
    [host emitCapture:capture from:oldEngine];
    [[NSNotificationCenter defaultCenter] postNotificationName:AVAudioEngineConfigurationChangeNotification object:oldEngine];
    dispatch_async(dispatch_get_main_queue(), ^{
        require(host, host.engine != oldEngine && host.queuedSamples == 0, "old graph was not retired");
        [host emitCapture:capture from:oldEngine];
        [host afterRecovery:^{
            require(host, host.starts == 3 && host.engine.isRunning, "command ran before the replacement graph started");
            require(host, [host captureFlags] == SPEECH_UNAVAILABLE, "fallback was lost after replacing the graph");
            [host emitCapture:capture from:oldEngine];
            [host emitCapture:capture from:host.engine];
            NSError *playError = nil;
            require(host, [host playback:payload error:&playError], "same-epoch playback failed on the new graph");
            dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 300 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
                [host.lock lock];
                NSArray<NSData *> *events = [host.events copy];
                BOOL failed = host.failure != nil;
                [host.lock unlock];
                require(host, !failed && events.count == 4 && host.queuedSamples == 0, "obsolete callbacks leaked or new playback did not complete");
                const uint8_t kinds[] = {2, 6, 2, 3};
                for (NSUInteger i = 0; i < 4; i++) {
                    require(host, ((const uint8_t *)events[i].bytes)[0] == kinds[i], "capture, route and playback events arrived out of order");
                }
                require(host, events[1].length == 21 && readU64(events[1], 5) == host.epoch &&
                        readU64(events[1], 13) == discarded, "route event did not retire the old queue");
                require(host, events[3].length == 21 && readU64(events[3], 5) == host.epoch &&
                        readU64(events[3], 13) == 480, "new playback was not acknowledged normally");
                fprintf(stderr, "NATIVE_ROUTE attempts=2 dropped_samples=%lu obsolete_acks=0 fallback=1\n", (unsigned long)discarded);
                [host stop];
                exit(0);
            });
        }];
    });
}

static NSArray<NSData *> *takeEvents(AudioHost *host) {
    [host.lock lock];
    NSArray<NSData *> *events = [host.events copy];
    [host.events removeAllObjects];
    BOOL failed = host.failure != nil;
    [host.lock unlock];
    require(host, !failed, "audio failed while checking gaps");
    return events;
}

// The last buffer of the reply, `scheduled` samples long, was queued at uptime `began`. The player
// has been dry for about 200 ms.
static void checkGaps(OutputHost *host, NSData *payload, NSTimeInterval began, double scheduled) {
    NSError *error = nil;
    double expected = (NSProcessInfo.processInfo.systemUptime - began) * 24000 - scheduled;
    require(host, [host playback:payload error:&error], "could not queue a late buffer");
    NSArray<NSData *> *events = takeEvents(host);
    require(host, events.count == 1 && events[0].length == 21 && ((const uint8_t *)events[0].bytes)[0] == 8 &&
            readU64(events[0], 5) == host.epoch, "a late buffer did not report one gap");
    double missing = readU64(events[0], 13);
    fprintf(stderr, "NATIVE_GAP missing_samples=%.0f expected=%.0f\n", missing, expected);
    // A device callback can take tens of milliseconds on a virtual machine.
    require(host, fabs(missing - expected) < 2400, "the gap has the wrong length");

    // The reply ends while that buffer is still queued, and the next one comes after a wait.
    uint64_t epoch = CFSwapInt64HostToLittle(host.epoch);
    NSData *finish = [NSData dataWithBytes:&epoch length:sizeof epoch];
    require(host, [host finish:finish error:&error], "could not end the reply");
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 300 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
        NSError *nextError = nil;
        require(host, [host playback:payload error:&nextError] && [host finish:finish error:&nextError],
                "could not queue the next reply");
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 300 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
            NSArray<NSData *> *played = takeEvents(host);
            require(host, played.count == 2 && host.queuedSamples == 0, "the replies did not play whole");
            for (NSData *event in played) {
                require(host, ((const uint8_t *)event.bytes)[0] == 3, "the wait between two replies is a gap");
            }
            checkRecovery(host, payload);
        });
    });
}

static void checkInventory(void) {
    const char *automatic[] = {"audio"};
    const char *manual[] = {"audio", "--manual"};
    const char *inventory[] = {"audio", "--devices"};
    const char *mixed[] = {"audio", "--devices", "--manual"};
    const char *manualExtra[] = {"audio", "--manual", "extra"};
    const char *prefix[] = {"audio", "--device"};
    const char *value[] = {"audio", "--devices=true"};
    require(nil, audioMode(1, automatic) == AudioAutomatic, "normal capture mode changed");
    require(nil, audioMode(2, manual) == AudioManual, "manual capture mode changed");
    require(nil, audioMode(2, inventory) == AudioInventory, "inventory routed to capture");
    require(nil, audioMode(3, mixed) == AudioInvalidArgs, "inventory accepted extra arguments");
    require(nil, audioMode(3, manualExtra) == AudioInvalidArgs, "manual capture accepted extra arguments");
    require(nil, audioMode(2, prefix) == AudioInvalidArgs, "inventory accepted an abbreviated flag");
    require(nil, audioMode(2, value) == AudioInvalidArgs, "inventory accepted a flag value");

    const UInt32 header = offsetof(AudioBufferList, mBuffers);
    const UInt32 size = header + 2 * sizeof(AudioBuffer);
    NSMutableData *storage = [NSMutableData dataWithLength:size];
    AudioBufferList *layout = storage.mutableBytes;
    AudioBuffer *buffers = layout->mBuffers;
    require(nil, channelLayout(layout, header - 1) == -1, "accepted a short stream header");
    require(nil, channelLayout(layout, header) == 0, "empty stream layout has channels");
    layout->mNumberBuffers = 2;
    require(nil, channelLayout(layout, size) == 0, "zero-channel buffers have channels");
    buffers[1].mNumberChannels = 2;
    require(nil, channelLayout(layout, size - 1) == -1, "accepted a truncated stream buffer");
    require(nil, channelLayout(layout, size) == 1, "missed channels in a later stream buffer");
    layout->mNumberBuffers = UINT32_MAX;
    require(nil, channelLayout(layout, size) == -1, "accepted an oversized stream buffer count");
}

int main(void) {
    @autoreleasepool {
        checkInventory();
        OutputHost *host = [OutputHost new];
        NSError *error = nil;
        require(host, [host start:&error], "output device did not start");
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
            require(host, NO, "timed out waiting for cancellation and recovery");
        });
        uint64_t epoch = 0;
        NSMutableData *payload = [NSMutableData dataWithBytes:&epoch length:sizeof epoch];
        [payload increaseLengthBy:480 * 2];
        for (int i = 0; i < 400; i++) {
            require(host, [host playback:payload error:&error], "could not schedule silent audio");
        }
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 200 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
            [host.lock lock];
            NSUInteger played = host.events.count;
            [host.events removeAllObjects];
            [host.lock unlock];
            require(host, played > 0, "positive control: no actual playback acknowledgments");

            // Not a whole number of buffers: the one that is playing counts in part.
            AVAudioFramePosition playing = [host playerTime];
            uint64_t nextEpoch = CFSwapInt64HostToLittle(1);
            NSError *clearError = nil;
            require(host, [host clear:[NSData dataWithBytes:&nextEpoch length:8] error:&clearError], "could not interrupt playback");
            dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 100 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
                [host.lock lock];
                NSUInteger obsolete = host.events.count;
                NSData *cleared = [host.events firstObject];
                BOOL clearAcknowledged = obsolete == 1 && cleared.length == 21 &&
                    ((const uint8_t *)cleared.bytes)[0] == 5 && readU64(cleared, 5) == 1;
                [host.events removeAllObjects];
                BOOL failed = host.failure != nil;
                [host.lock unlock];
                require(host, !failed && clearAcknowledged, "clear acknowledgment missing or obsolete playback acknowledgments leaked");
                require(host, host.queuedSamples == 0, "cancelled samples remain pending");
                double unplayed = readU64(cleared, 13);
                fprintf(stderr, "NATIVE_UNPLAYED samples=%.0f expected=%.0f\n", unplayed, 400.0 * 480 - playing);
                require(host, playing > 0 && fabs(unplayed - (400.0 * 480 - playing)) < 2400,
                        "the clear reported the wrong unplayed length");

                NSMutableData *nextPayload = [payload mutableCopy];
                memcpy(nextPayload.mutableBytes, &nextEpoch, 8);
                NSError *playError = nil;
                NSTimeInterval began = NSProcessInfo.processInfo.systemUptime;
                for (int i = 0; i < 5; i++) {
                    require(host, [host playback:nextPayload error:&playError], "next playback did not start");
                }
                dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 300 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
                    [host.lock lock];
                    NSUInteger completed = host.events.count;
                    [host.events removeAllObjects];
                    BOOL failed = host.failure != nil;
                    [host.lock unlock];
                    require(host, !failed && completed == 5 && host.queuedSamples == 0, "next playback did not complete normally");
                    fprintf(stderr, "NATIVE_CANCEL buffers=400 clear_applied=1 obsolete_acks=0 overflow=0 next_epoch_completed=5 pending_samples=0\n");
                    checkGaps(host, nextPayload, began, 5 * 480);
                });
            });
        });
        dispatch_main();
    }
    return 0;
}
