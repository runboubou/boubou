// Test-only experiment. Never infer actual endpoints or zero-fallback safety from readback.
// Build like audio_tests.m, adding -framework AudioToolbox. Run from a signed app with
// the existing microphone-purpose plist. No hardware is opened by --help or bad arguments.
#define main boubouAudioEntry
#include "audio.m"
#undef main
#import <AudioToolbox/AudioToolbox.h>
#include <stdlib.h>
#include <fcntl.h>
#include <unistd.h>
#include "audio_route_probe_checks.h"

// Marker strengths are accumulated, never audio samples. Use disposable tones only.
static _Atomic uint64_t marker440, marker880, markerBuffers;
static _Atomic bool captureEnabled;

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
        "Indices are ephemeral. Confirm the selected devices on the controlling terminal in this invocation.\n"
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

// Voice processing adds private aggregates that only this process sees. They are not routes.
// An aggregate that cannot be read stays in the census, so the probe stops instead of guessing.
static BOOL privateAggregate(AudioDeviceID id) {
    const AudioObjectPropertyAddress classAddress = { kAudioObjectPropertyClass, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
    UInt32 kind = 0;
    if (!inventoryUInt32(id, &classAddress, &kind) || kind != kAudioAggregateDeviceClassID) return NO;
    const AudioObjectPropertyAddress address = { kAudioAggregateDevicePropertyComposition, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
    CFDictionaryRef composition = NULL;
    UInt32 size = sizeof composition;
    if (AudioObjectGetPropertyData(id, &address, 0, NULL, &size, &composition) != noErr || !composition) return NO;
    CFTypeRef value = CFDictionaryGetValue(composition, CFSTR(kAudioAggregateDeviceIsPrivateKey));
    int isPrivate = 0;
    BOOL result = value && CFGetTypeID(value) == CFNumberGetTypeID() &&
        CFNumberGetValue(value, kCFNumberIntType, &isPrivate) && isPrivate;
    CFRelease(composition);
    return result;
}

static NSData *devices(void) {
    const AudioObjectPropertyAddress address = { kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &address, 0, NULL, &size) != noErr ||
        size > InventoryLimit || size % sizeof(AudioDeviceID)) return nil;
    NSMutableData *data = [NSMutableData dataWithLength:size];
    if (size && (AudioObjectGetPropertyData(kAudioObjectSystemObject, &address, 0, NULL, &size, data.mutableBytes) != noErr ||
                 size > data.length || size % sizeof(AudioDeviceID))) return nil;
    const AudioDeviceID *ids = data.bytes;
    NSMutableData *census = [NSMutableData data];
    for (NSUInteger i = 0; i < size / sizeof *ids; i++)
        if (!privateAggregate(ids[i])) [census appendBytes:&ids[i] length:sizeof ids[i]];
    return census;
}

static CFStringRef copyDeviceName(AudioDeviceID id) {
    AudioObjectPropertyAddress address = { kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
    CFStringRef name = NULL;
    UInt32 size = sizeof name;
    if (AudioObjectGetPropertyData(id, &address, 0, NULL, &size, &name) != noErr ||
        size != sizeof name || !name) return NULL;
    return name;
}

// Device names never go to redirected output. Escape every non-ASCII/control byte.
static BOOL describeDevice(FILE *tty, AudioDeviceID id, const char *role, unsigned long index) {
    CFStringRef name = copyDeviceName(id);
    if (!name) return NO;
    char text[1024];
    BOOL ok = CFStringGetCString(name, text, sizeof text, kCFStringEncodingUTF8);
    CFRelease(name);
    if (!ok) return NO;
    fprintf(tty, "%s index=%lu device_id=%u name=", role, index, (unsigned)id);
    for (const unsigned char *p = (const unsigned char *)text; *p; p++) {
        if (*p >= 0x20 && *p <= 0x7e && *p != '\\') fputc(*p, tty);
        else fprintf(tty, "\\x%02x", *p);
    }
    fputc('\n', tty);
    return !ferror(tty);
}

static BOOL sameCensus(NSData *snapshot) {
    NSData *current = devices();
    return current && [snapshot isEqualToData:current];
}

// A duplicate name in the same direction cannot be identified reliably by this UI.
static BOOL uniqueName(NSData *snapshot, NSUInteger selected, AudioObjectPropertyScope scope) {
    const AudioDeviceID *ids = snapshot.bytes;
    CFStringRef name = copyDeviceName(ids[selected]);
    if (!name) return NO;
    BOOL unique = YES;
    for (NSUInteger i = 0; i < snapshot.length / sizeof *ids; i++) {
        if (i == selected || deviceChannels(ids[i], scope) != 1) continue;
        CFStringRef other = copyDeviceName(ids[i]);
        if (!other) { unique = NO; break; }
        BOOL equal = CFEqual(name, other);
        CFRelease(other);
        if (equal) { unique = NO; break; }
    }
    CFRelease(name);
    return unique;
}

static BOOL confirmDevices(FILE *tty, NSData *snapshot, unsigned long input, unsigned long output) {
    const AudioDeviceID *ids = snapshot.bytes;
    if (!sameCensus(snapshot) ||
        !uniqueName(snapshot, input, kAudioDevicePropertyScopeInput) ||
        !uniqueName(snapshot, output, kAudioDevicePropertyScopeOutput) ||
        !describeDevice(tty, ids[input], "INPUT", input) ||
        !describeDevice(tty, ids[output], "OUTPUT", output)) return NO;
    fprintf(tty, "Confirm these exact devices for this experiment (type YES): ");
    if (fflush(tty)) return NO;
    char answer[16];
    if (!fgets(answer, sizeof answer, tty) || !probe_confirmed(answer)) return NO;
    return sameCensus(snapshot) &&
        deviceChannels(ids[input], kAudioDevicePropertyScopeInput) == 1 &&
        deviceChannels(ids[output], kAudioDevicePropertyScopeOutput) == 1;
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
    printf("%s readback_host_ticks=%llu census_same=%d\n", stage,
           (unsigned long long)mach_absolute_time(), sameCensus(snapshot));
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

static BOOL bindUnit(AudioUnit unit, AudioUnitElement element, AudioDeviceID id) {
    OSStatus status = unit ? AudioUnitSetProperty(unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, element, &id, sizeof id) : -1;
    printf("write element=%u status=%d\n", (unsigned)element, (int)status);
    return status == noErr;
}

static BOOL pinned(AudioUnit inputUnit, AudioUnit outputUnit, AudioDeviceID input, AudioDeviceID output, NSData *snapshot) {
    AudioDeviceID actualInput = kAudioObjectUnknown, actualOutput = kAudioObjectUnknown;
    UInt32 inputSize = sizeof actualInput, outputSize = sizeof actualOutput;
    OSStatus a = inputUnit ? AudioUnitGetProperty(inputUnit, kAudioOutputUnitProperty_CurrentDevice,
        kAudioUnitScope_Global, 1, &actualInput, &inputSize) : -1;
    OSStatus b = outputUnit ? AudioUnitGetProperty(outputUnit, kAudioOutputUnitProperty_CurrentDevice,
        kAudioUnitScope_Global, 0, &actualOutput, &outputSize) : -1;
    BOOL ok = probe_pins_match(a, inputSize, actualInput, b, outputSize, actualOutput,
                               input, output, sameCensus(snapshot));
    if (!ok) fprintf(stderr, "device pin or census changed; aborting\n");
    return ok;
}

static int rawProbe(AudioDeviceID input, AudioDeviceID output, NSData *snapshot) {
    if (!sameCensus(snapshot)) return 1;
    AudioComponentDescription desc = { kAudioUnitType_Output, kAudioUnitSubType_VoiceProcessingIO, kAudioUnitManufacturer_Apple, 0, 0 };
    AudioComponent component = AudioComponentFindNext(NULL, &desc);
    AudioUnit unit = NULL;
    OSStatus status = component ? AudioComponentInstanceNew(component, &unit) : -1;
    printf("raw create_status=%d\n", (int)status);
    if (status != noErr || !unit) return 1;
    unitState("raw-before", "unit", unit, snapshot);
    BOOL inputWritten = bindUnit(unit, 1, input);
    unitState("raw-after-input", "unit", unit, snapshot);
    BOOL outputWritten = inputWritten && bindUnit(unit, 0, output);
    unitState("raw-after-output", "unit", unit, snapshot);
    BOOL ok = inputWritten && outputWritten && pinned(unit, unit, input, output, snapshot);
    AudioComponentInstanceDispose(unit);
    return ok ? 0 : 1;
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
    if (!sameCensus(snapshot)) { fprintf(stderr, "device census changed\n"); return 1; }
    AVAudioEngine *engine = [[AVAudioEngine alloc] init];
    graphState("before-voice", engine, snapshot);
    NSError *error = nil;
    BOOL enabled = [engine.inputNode setVoiceProcessingEnabled:YES error:&error];
    printf("enable_voice=%d\n", enabled);
    if (!enabled) return 1;
    engine.inputNode.voiceProcessingBypassed = NO;
    graphState("after-voice", engine, snapshot);
    BOOL inputWritten = bindUnit(engine.inputNode.audioUnit, 1, inputID);
    graphState("after-input-write", engine, snapshot);
    BOOL outputWritten = inputWritten && bindUnit(engine.outputNode.audioUnit, 0, outputID);
    graphState("after-output-write", engine, snapshot);
    if (!inputWritten || !outputWritten ||
        !pinned(engine.inputNode.audioUnit, engine.outputNode.audioUnit, inputID, outputID, snapshot)) return 1;
    AVAudioFormat *format = [engine.inputNode outputFormatForBus:0];
    if (format.sampleRate <= 0 || !format.channelCount) { fprintf(stderr, "invalid input format\n"); return 1; }
    // The voice-processing input can have many more channels than the output.
    AVAudioFormat *outputFormat = [engine.outputNode inputFormatForBus:0];
    if (outputFormat.sampleRate <= 0 || !outputFormat.channelCount) { fprintf(stderr, "invalid output format\n"); return 1; }
    AVAudioFormat *markerFormat = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:format.sampleRate channels:outputFormat.channelCount];
    if (!markerFormat) { fprintf(stderr, "invalid marker format\n"); return 1; }
    AVAudioPlayerNode *player = [[AVAudioPlayerNode alloc] init];
    [engine attachNode:player];
    [engine connect:player to:engine.mainMixerNode format:markerFormat];
    [engine connect:engine.mainMixerNode to:engine.outputNode format:outputFormat];
    [engine.inputNode installTapOnBus:0 bufferSize:1024 format:nil block:^(AVAudioPCMBuffer *buffer, AVAudioTime *when) {
        (void)when;
        if (!atomic_load_explicit(&captureEnabled, memory_order_acquire)) return;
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
    dispatch_queue_t sampler = dispatch_queue_create("audio-route-probe.sampler", DISPATCH_QUEUE_SERIAL);
    // Only the main queue owns the engine. A notification must both originate
    // and be read back in the running generation, never across a phase boundary.
    __block _Atomic uint64_t runningGeneration = 0;
    id observer = [[NSNotificationCenter defaultCenter] addObserverForName:AVAudioEngineConfigurationChangeNotification object:engine queue:nil usingBlock:^(NSNotification *note) {
        (void)note;
        uint64_t posted = mach_absolute_time();
        uint64_t generation = atomic_load_explicit(&runningGeneration, memory_order_acquire);
        dispatch_async(sampler, ^{
            printf("notification posting_host_ticks=%llu\n", (unsigned long long)posted);
            fflush(stdout);
        });
        dispatch_async(dispatch_get_main_queue(), ^{
            if (generation && generation == atomic_load_explicit(&runningGeneration, memory_order_acquire))
                graphState("notification-state-deferred", engine, snapshot);
        });
    }];
    [engine prepare];
    graphState("after-prepare", engine, snapshot);
    if (!pinned(engine.inputNode.audioUnit, engine.outputNode.audioUnit, inputID, outputID, snapshot)) {
        [[NSNotificationCenter defaultCenter] removeObserver:observer];
        [engine.inputNode removeTapOnBus:0];
        return 1;
    }
    if (![engine startAndReturnError:&error]) {
        fprintf(stderr, "engine start failed\n");
        [[NSNotificationCenter defaultCenter] removeObserver:observer];
        [engine.inputNode removeTapOnBus:0];
        return 1;
    }
    graphState("after-start", engine, snapshot);
    if (!pinned(engine.inputNode.audioUnit, engine.outputNode.audioUnit, inputID, outputID, snapshot)) {
        [engine stop];
        [[NSNotificationCenter defaultCenter] removeObserver:observer];
        [engine.inputNode removeTapOnBus:0];
        return 1;
    }
    atomic_store_explicit(&captureEnabled, true, memory_order_release);
    // Synthetic marker only, continuously queued; independent monitors decide where it went.
    AVAudioPCMBuffer *tone = [[AVAudioPCMBuffer alloc] initWithPCMFormat:markerFormat frameCapacity:(AVAudioFrameCount)markerFormat.sampleRate];
    if (!tone || !tone.floatChannelData) {
        fprintf(stderr, "unsupported synthetic marker format\n");
        atomic_store_explicit(&captureEnabled, false, memory_order_release);
        [engine stop];
        [[NSNotificationCenter defaultCenter] removeObserver:observer];
        [engine.inputNode removeTapOnBus:0];
        return 1;
    }
    tone.frameLength = tone.frameCapacity;
    for (AVAudioChannelCount channel = 0; channel < markerFormat.channelCount; channel++)
        for (AVAudioFrameCount i = 0; i < tone.frameLength; i++)
            tone.floatChannelData[channel][i] = 0.05f * sinf(2.0f * (float)M_PI * 997.0f * i / (float)format.sampleRate);
    [player scheduleBuffer:tone atTime:nil options:AVAudioPlayerNodeBufferLoops completionHandler:nil];
    [player play];
    dispatch_source_t timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, sampler);
    dispatch_source_set_timer(timer, DISPATCH_TIME_NOW, 250 * NSEC_PER_MSEC, 25 * NSEC_PER_MSEC);
    // The main queue may be deliberately blocked: sample HAL only here.
    dispatch_source_set_event_handler(timer, ^{
        printf("sample-hal host_ticks=%llu census_same=%d\n",
               (unsigned long long)mach_absolute_time(), sameCensus(snapshot));
        markerState();
        fflush(stdout);
    });
    dispatch_semaphore_t cancelled = dispatch_semaphore_create(0);
    dispatch_source_set_cancel_handler(timer, ^{ dispatch_semaphore_signal(cancelled); });
    dispatch_resume(timer);
    atomic_store_explicit(&runningGeneration, 1, memory_order_release);
    NSDate *until = [NSDate dateWithTimeIntervalSinceNow:(NSTimeInterval)seconds];
    if (delay) [NSThread sleepForTimeInterval:(NSTimeInterval)delay];
    while (until.timeIntervalSinceNow > 0) {
        [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.25]];
    }
    atomic_store_explicit(&runningGeneration, 0, memory_order_release);
    dispatch_source_cancel(timer);
    [[NSNotificationCenter defaultCenter] removeObserver:observer];
    dispatch_semaphore_wait(cancelled, DISPATCH_TIME_FOREVER);
    dispatch_sync(sampler, ^{});
    graphState("steady-end", engine, snapshot);
    atomic_store_explicit(&captureEnabled, false, memory_order_release);
    [player stop];
    [engine stop];
    [engine.inputNode removeTapOnBus:0];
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
        FILE *tty = NULL;
        if (!list) {
            int fd = open("/dev/tty", O_RDWR | O_CLOEXEC);
            if (fd < 0 || !isatty(fd) || !(tty = fdopen(fd, "r+"))) {
                if (fd >= 0) close(fd);
                fprintf(stderr, "controlling terminal required for device confirmation\n");
                return 1;
            }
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
        BOOL confirmed = confirmDevices(tty, snapshot, input, output);
        fclose(tty);
        if (!confirmed) { fprintf(stderr, "device confirmation or census check failed\n"); return 1; }
        return raw ? rawProbe(ids[input], ids[output], snapshot) : engineProbe(ids[input], ids[output], snapshot, seconds, delay);
    }
}
