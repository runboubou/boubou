// Test-only experiment. Never infer actual endpoints or zero-fallback safety from readback.
// Build like audio_tests.m, adding -framework AudioToolbox. Run from a signed app with
// the existing microphone-purpose plist. No hardware is opened by --help or bad arguments.
#define main boubouAudioEntry
#include "audio.m"
#undef main
#import <AudioToolbox/AudioToolbox.h>
#include <stdlib.h>

// Marker strengths are accumulated, never audio samples. Use disposable tones only.
static _Atomic uint64_t marker440, marker880, markerBuffers;

static void markerState(void) {
    printf("input_markers host_ticks=%llu buffers=%llu power440_sum=%llu power880_sum=%llu\n",
           (unsigned long long)mach_absolute_time(),
           (unsigned long long)atomic_load_explicit(&markerBuffers, memory_order_relaxed),
           (unsigned long long)atomic_load_explicit(&marker440, memory_order_relaxed),
           (unsigned long long)atomic_load_explicit(&marker880, memory_order_relaxed));
    fflush(stdout);
}

static void usage(void) {
    fprintf(stderr,
        "Usage: audio-route-probe --help | --list | --engine INPUT_INDEX OUTPUT_INDEX SECONDS [MAIN_DELAY] | --raw INPUT_INDEX OUTPUT_INDEX\n"
        "Indices are ephemeral and enumeration order can change between invocations. Verify devices privately.\n"
        "--engine requests microphone permission, captures and discards input, and plays a synthetic tone.\n"
        "MAIN_DELAY blocks the main queue for up to SECONDS after playback starts; use independent monitors.\n"
        "Feed 440 Hz and 880 Hz synthetic tones to the two inputs; cumulative marker strengths are sampled over time.\n"
        "Use independent output monitors; readback and notifications do not prove actual routing.\n"
        "Test unplug, same-format replacement, quick reconnect, default changes and setup loss under observation.\n"
        "Never publish device names, UIDs, or recordings. Raw VPIO only tests binding/readback, not audio.\n");
}

static BOOL number(const char *text, unsigned long *value) {
    if (!text || !*text) return NO;
    for (const char *p = text; *p; p++) if (*p < '0' || *p > '9') return NO;
    errno = 0;
    char *end;
    unsigned long result = strtoul(text, &end, 10);
    if (errno || *end) return NO;
    *value = result;
    return YES;
}

static NSData *devices(void) {
    const AudioObjectPropertyAddress address = { kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &address, 0, NULL, &size) != noErr ||
        size > InventoryLimit || size % sizeof(AudioDeviceID)) return nil;
    NSMutableData *data = [NSMutableData dataWithLength:size];
    if (size && (AudioObjectGetPropertyData(kAudioObjectSystemObject, &address, 0, NULL, &size, data.mutableBytes) != noErr ||
                 size > data.length || size % sizeof(AudioDeviceID))) return nil;
    data.length = size;
    return data;
}

static long indexOf(NSData *snapshot, AudioDeviceID id) {
    const AudioDeviceID *ids = snapshot.bytes;
    for (NSUInteger i = 0; i < snapshot.length / sizeof *ids; i++) if (ids[i] == id) return (long)i;
    return -1;
}

static void unitState(const char *stage, const char *node, AudioUnit unit, NSData *snapshot) {
    if (!unit) { printf("%s %s unit=none\n", stage, node); return; }
    AudioComponentDescription description = {0};
    OSStatus componentStatus = AudioComponentGetDescription(AudioComponentInstanceGetComponent(unit), &description);
    printf("%s %s subtype=%08x component_status=%d", stage, node, (unsigned)description.componentSubType, (int)componentStatus);
    for (AudioUnitElement element = 0; element <= 1; element++) {
        AudioDeviceID id = kAudioObjectUnknown;
        UInt32 size = sizeof id;
        OSStatus status = AudioUnitGetProperty(unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, element, &id, &size);
        printf(" e%u_status=%d e%u_size=%u e%u_index=%ld", (unsigned)element, (int)status,
               (unsigned)element, (unsigned)size, (unsigned)element,
               status == noErr && size == sizeof id ? indexOf(snapshot, id) : -1L);
    }
    putchar('\n');
}

static void graphState(const char *stage, AVAudioEngine *engine, NSData *snapshot) {
    AVAudioInputNode *input = engine.inputNode;
    AVAudioOutputNode *output = engine.outputNode;
    AudioUnit inUnit = input.audioUnit, outUnit = output.audioUnit;
    AVAudioFormat *inFormat = [input outputFormatForBus:0], *outFormat = [output inputFormatForBus:0];
    printf("%s shared=%d voice=%d bypass=%d input_rate=%.0f input_channels=%u output_rate=%.0f output_channels=%u\n",
           stage, inUnit && inUnit == outUnit, input.voiceProcessingEnabled, input.voiceProcessingBypassed,
           inFormat.sampleRate, (unsigned)inFormat.channelCount, outFormat.sampleRate, (unsigned)outFormat.channelCount);
    unitState(stage, "input", inUnit, snapshot);
    unitState(stage, "output", outUnit, snapshot);
    fflush(stdout);
}

static void bindUnit(AudioUnit unit, AudioUnitElement element, AudioDeviceID id) {
    OSStatus status = unit ? AudioUnitSetProperty(unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, element, &id, sizeof id) : -1;
    printf("write element=%u status=%d\n", (unsigned)element, (int)status);
}

static int rawProbe(AudioDeviceID input, AudioDeviceID output, NSData *snapshot) {
    AudioComponentDescription desc = { kAudioUnitType_Output, kAudioUnitSubType_VoiceProcessingIO, kAudioUnitManufacturer_Apple, 0, 0 };
    AudioComponent component = AudioComponentFindNext(NULL, &desc);
    AudioUnit unit = NULL;
    OSStatus status = component ? AudioComponentInstanceNew(component, &unit) : -1;
    printf("raw create_status=%d\n", (int)status);
    if (status != noErr || !unit) return 1;
    unitState("raw-before", "unit", unit, snapshot);
    bindUnit(unit, 1, input);
    unitState("raw-after-input", "unit", unit, snapshot);
    bindUnit(unit, 0, output);
    unitState("raw-after-output", "unit", unit, snapshot);
    AudioComponentInstanceDispose(unit);
    return 0;
}

static int engineProbe(AudioDeviceID inputID, AudioDeviceID outputID, NSData *snapshot, unsigned long seconds, unsigned long delay) {
    dispatch_semaphore_t permission = dispatch_semaphore_create(0);
    __block BOOL granted = NO;
    [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(BOOL allowed) {
        granted = allowed;
        dispatch_semaphore_signal(permission);
    }];
    dispatch_semaphore_wait(permission, DISPATCH_TIME_FOREVER);
    if (!granted) { fprintf(stderr, "microphone permission denied\n"); return 1; }
    AVAudioEngine *engine = [[AVAudioEngine alloc] init];
    graphState("before-voice", engine, snapshot);
    NSError *error = nil;
    BOOL enabled = [engine.inputNode setVoiceProcessingEnabled:YES error:&error];
    printf("enable_voice=%d\n", enabled);
    if (!enabled) return 1;
    engine.inputNode.voiceProcessingBypassed = NO;
    graphState("after-voice", engine, snapshot);
    bindUnit(engine.inputNode.audioUnit, 1, inputID);
    graphState("after-input-write", engine, snapshot);
    bindUnit(engine.outputNode.audioUnit, 0, outputID);
    graphState("after-output-write", engine, snapshot);
    AVAudioFormat *format = [engine.inputNode outputFormatForBus:0];
    if (format.sampleRate <= 0 || !format.channelCount) { fprintf(stderr, "invalid input format\n"); return 1; }
    AVAudioFormat *markerFormat = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:format.sampleRate channels:format.channelCount];
    if (!markerFormat) { fprintf(stderr, "invalid marker format\n"); return 1; }
    AVAudioPlayerNode *player = [[AVAudioPlayerNode alloc] init];
    [engine attachNode:player];
    [engine connect:player to:engine.mainMixerNode format:markerFormat];
    [engine connect:engine.mainMixerNode to:engine.outputNode format:format];
    [engine.inputNode installTapOnBus:0 bufferSize:1024 format:nil block:^(AVAudioPCMBuffer *buffer, AVAudioTime *when) {
        (void)when;
        const float *samples = buffer.floatChannelData ? buffer.floatChannelData[0] : NULL;
        AVAudioFrameCount frames = buffer.frameLength;
        if (!samples || !frames || buffer.format.sampleRate <= 0) return;
        double a = 0, b = 0, c = 0, d = 0;
        for (AVAudioFrameCount i = 0; i < frames; i++) {
            double sample = samples[i * buffer.stride];
            if (!isfinite(sample)) continue;
            double phase = 2.0 * M_PI * i / buffer.format.sampleRate;
            a += sample * cos(440 * phase); b += sample * sin(440 * phase);
            c += sample * cos(880 * phase); d += sample * sin(880 * phase);
        }
        double scale = 1000000.0 / ((double)frames * frames);
        atomic_fetch_add_explicit(&marker440, (uint64_t)fmin((a*a + b*b) * scale, 1000000), memory_order_relaxed);
        atomic_fetch_add_explicit(&marker880, (uint64_t)fmin((c*c + d*d) * scale, 1000000), memory_order_relaxed);
        atomic_fetch_add_explicit(&markerBuffers, 1, memory_order_relaxed);
    }];
    id observer = [[NSNotificationCenter defaultCenter] addObserverForName:AVAudioEngineConfigurationChangeNotification object:engine queue:[NSOperationQueue mainQueue] usingBlock:^(NSNotification *note) {
        (void)note;
        printf("notification host_ticks=%llu\n", (unsigned long long)mach_absolute_time());
        fflush(stdout);
    }];
    [engine prepare];
    graphState("after-prepare", engine, snapshot);
    if (![engine startAndReturnError:&error]) {
        fprintf(stderr, "engine start failed\n");
        [[NSNotificationCenter defaultCenter] removeObserver:observer];
        [engine.inputNode removeTapOnBus:0];
        return 1;
    }
    graphState("after-start", engine, snapshot);
    // Synthetic marker only, continuously queued; independent monitors decide where it went.
    AVAudioPCMBuffer *tone = [[AVAudioPCMBuffer alloc] initWithPCMFormat:markerFormat frameCapacity:(AVAudioFrameCount)markerFormat.sampleRate];
    if (!tone || !tone.floatChannelData) {
        fprintf(stderr, "unsupported synthetic marker format\n");
        [engine stop];
        [[NSNotificationCenter defaultCenter] removeObserver:observer];
        [engine.inputNode removeTapOnBus:0];
        return 1;
    }
    tone.frameLength = tone.frameCapacity;
    for (AVAudioChannelCount channel = 0; channel < format.channelCount; channel++)
        for (AVAudioFrameCount i = 0; i < tone.frameLength; i++)
            tone.floatChannelData[channel][i] = 0.05f * sinf(2.0f * (float)M_PI * 997.0f * i / (float)format.sampleRate);
    [player scheduleBuffer:tone atTime:nil options:AVAudioPlayerNodeBufferLoops completionHandler:nil];
    [player play];
    NSDate *until = [NSDate dateWithTimeIntervalSinceNow:(NSTimeInterval)seconds];
    if (delay) [NSThread sleepForTimeInterval:(NSTimeInterval)delay];
    while (until.timeIntervalSinceNow > 0) {
        [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.25]];
        markerState();
    }
    graphState("steady-end", engine, snapshot);
    [player stop];
    [engine stop];
    [engine.inputNode removeTapOnBus:0];
    [[NSNotificationCenter defaultCenter] removeObserver:observer];
    markerState();
    return 0;
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        if (argc == 2 && !strcmp(argv[1], "--help")) { usage(); return 0; }
        BOOL list = argc == 2 && !strcmp(argv[1], "--list");
        BOOL raw = argc == 4 && !strcmp(argv[1], "--raw");
        BOOL engine = (argc == 5 || argc == 6) && !strcmp(argv[1], "--engine");
        unsigned long input = 0, output = 0, seconds = 0, delay = 0;
        if (!list && !raw && !engine) { usage(); return 2; }
        if ((raw || engine) && (!number(argv[2], &input) || !number(argv[3], &output) ||
            (engine && (!number(argv[4], &seconds) || seconds == 0 || seconds > 300 ||
                        (argc == 6 && (!number(argv[5], &delay) || delay > seconds)))))) {
            usage(); return 2;
        }
        NSData *snapshot = devices();
        if (!snapshot) { fprintf(stderr, "device enumeration failed\n"); return 1; }
        const AudioDeviceID *ids = snapshot.bytes;
        NSUInteger count = snapshot.length / sizeof *ids;
        if (list) {
            UInt32 defaultIn = kAudioObjectUnknown, defaultOut = kAudioObjectUnknown;
            const AudioObjectPropertyAddress outAddress = { kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
            BOOL haveIn = inventoryUInt32(kAudioObjectSystemObject, &defaultInputAddress, &defaultIn);
            BOOL haveOut = inventoryUInt32(kAudioObjectSystemObject, &outAddress, &defaultOut);
            for (NSUInteger i = 0; i < count; i++)
                printf("index=%lu input=%d output=%d default_input=%d default_output=%d\n", (unsigned long)i,
                       deviceChannels(ids[i], kAudioDevicePropertyScopeInput), deviceChannels(ids[i], kAudioDevicePropertyScopeOutput),
                       haveIn && ids[i] == defaultIn, haveOut && ids[i] == defaultOut);
            return 0;
        }
        if (input >= count || output >= count || deviceChannels(ids[input], kAudioDevicePropertyScopeInput) != 1 ||
            deviceChannels(ids[output], kAudioDevicePropertyScopeOutput) != 1) {
            fprintf(stderr, "indices unavailable or wrong direction; repeat --list\n"); return 2;
        }
        return raw ? rawProbe(ids[input], ids[output], snapshot) : engineProbe(ids[input], ids[output], snapshot, seconds, delay);
    }
}
