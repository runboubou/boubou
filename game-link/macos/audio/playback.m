// One output graph per game. Only hardware completion callbacks and route notifications
// enter from other threads. Starting the speaker never opens an input node.
#import <AVFoundation/AVFoundation.h>
#import <CoreAudio/CoreAudio.h>

@interface BouSpeaker : NSObject {
@public
    AVAudioEngine *engine;
    AVAudioPlayerNode *player;
    AVAudioFormat *format;
    id route;
    AudioDeviceID output;
    AVAudioFramePosition scheduledEnd;
    NSUInteger epoch;
    NSUInteger queued;
    NSUInteger completed;
}
@property (atomic) BOOL lost;
@end

@implementation BouSpeaker
- (void)dealloc {
    if (route) [NSNotificationCenter.defaultCenter removeObserver:route];
}
@end

static AudioDeviceID defaultOutput(void) {
    AudioObjectPropertyAddress address = {
        kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain
    };
    AudioDeviceID id;
    UInt32 size = sizeof id;
    return AudioObjectGetPropertyData(kAudioObjectSystemObject, &address, 0, NULL, &size, &id) == noErr
        ? id : kAudioObjectUnknown;
}

bool bou_output_available(void) {
    return defaultOutput() != kAudioObjectUnknown;
}

void *bou_speaker_new(void) {
    @autoreleasepool {
        BouSpeaker *speaker = [BouSpeaker new];
        speaker->output = defaultOutput();
        if (speaker->output == kAudioObjectUnknown) return NULL;
        AVAudioEngine *engine = speaker->engine = [AVAudioEngine new];
        AVAudioFormat *device = [engine.outputNode outputFormatForBus:0];
        if (!device.channelCount || device.sampleRate <= 0) return NULL;
        speaker->format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:24000 channels:1];
        speaker->player = [AVAudioPlayerNode new];
        [engine attachNode:speaker->player];
        [engine connect:speaker->player to:engine.mainMixerNode format:speaker->format];
        __weak BouSpeaker *weak = speaker;
        speaker->route = [NSNotificationCenter.defaultCenter
            addObserverForName:AVAudioEngineConfigurationChangeNotification object:engine queue:nil
            usingBlock:^(NSNotification *__unused note) { weak.lost = YES; }];
        if (![engine startAndReturnError:NULL] || !engine.running) return NULL;
        [speaker->player play];
        return (__bridge_retained void *)speaker;
    }
}

void bou_speaker_drop(void *handle) {
    @autoreleasepool {
        BouSpeaker *speaker = CFBridgingRelease(handle);
        [speaker->player stop];
        [speaker->engine stop];
    }
}

static AVAudioFramePosition playerTime(BouSpeaker *speaker) {
    AVAudioPlayerNode *player = speaker->player;
    AVAudioTime *rendered = player.lastRenderTime;
    AVAudioTime *time = rendered ? [player playerTimeForNodeTime:rendered] : nil;
    if (!time.isSampleTimeValid || time.sampleRate <= 0) return 0;
    return MAX(0, (AVAudioFramePosition)llround(time.sampleTime * 24000.0 / time.sampleRate));
}

// A negative value means playback was interrupted by the device.
intptr_t bou_speaker_pending(void *handle) {
    @autoreleasepool {
        BouSpeaker *speaker = (__bridge BouSpeaker *)handle;
        if (speaker.lost || !speaker->engine.running || speaker->output != defaultOutput()) {
            speaker.lost = YES;
            return -1;
        }
        @synchronized (speaker) {
            speaker->queued -= speaker->completed;
            speaker->completed = 0;
            return speaker->queued;
        }
    }
}

// Gap since the last buffer ended, in samples. The Rust host marks reply boundaries.
intptr_t bou_speaker_play(void *handle, const int16_t *samples, size_t count) {
    @autoreleasepool {
        BouSpeaker *speaker = (__bridge BouSpeaker *)handle;
        intptr_t pending = bou_speaker_pending(handle);
        if (pending < 0 || count > 24000 * 30 - (size_t)pending) return -1;
        AVAudioPCMBuffer *buffer = [[AVAudioPCMBuffer alloc] initWithPCMFormat:speaker->format frameCapacity:(AVAudioFrameCount)count];
        if (!buffer.floatChannelData) return -1;
        buffer.frameLength = (AVAudioFrameCount)count;
        float *output = buffer.floatChannelData[0];
        for (size_t i = 0; i < count; i++) output[i] = samples[i] / 32768.0f;
        AVAudioFramePosition now = playerTime(speaker);
        AVAudioFramePosition gap = MAX(0, now - speaker->scheduledEnd);
        speaker->scheduledEnd = MAX(speaker->scheduledEnd, now) + count;
        NSUInteger epoch = speaker->epoch;
        @synchronized (speaker) { speaker->queued += count; }
        __weak BouSpeaker *weak = speaker;
        [speaker->player scheduleBuffer:buffer completionCallbackType:AVAudioPlayerNodeCompletionDataPlayedBack
            completionHandler:^(AVAudioPlayerNodeCompletionCallbackType __unused type) {
                BouSpeaker *current = weak;
                // AVAudioPlayerNode.stop waits on this callback while holding the engine lock.
                // Check the engine only when the game loop drains the completions.
                if (!current) return;
                @synchronized (current) {
                    if (current->epoch == epoch && !current.lost) current->completed += count;
                }
            }];
        return gap;
    }
}

// Stop resets player time. Count the partial buffer before it does so.
size_t bou_speaker_clear(void *handle) {
    @autoreleasepool {
        BouSpeaker *speaker = (__bridge BouSpeaker *)handle;
        AVAudioFramePosition now = speaker->engine.running ? playerTime(speaker) : 0;
        size_t unplayed;
        @synchronized (speaker) {
            // A route change can precede the poll that drains completed buffers.
            unplayed = speaker->queued - speaker->completed;
            if (!speaker.lost && now > 0) {
                AVAudioFramePosition left = MAX(0, speaker->scheduledEnd - now);
                unplayed = MIN(unplayed, (size_t)left);
            }
            speaker->queued = speaker->completed = 0;
            speaker->scheduledEnd = 0;
            speaker->epoch++;
        }
        [speaker->player stop];
        if (speaker->engine.running && !speaker.lost) [speaker->player play];
        return unplayed;
    }
}
