// Test-only experiment. Never infer actual endpoints or zero-fallback safety from readback.
// Build like audio_tests.m, adding -framework AudioToolbox. Run from a signed app with
// a microphone-purpose plist. No hardware is opened by --help or bad arguments.
//
// To repeat a measurement (macOS 14 or later; earlier versions always end inconclusive):
// 1. Quiet the room. Play a steady 440 Hz tone into the microphone under test, and 880 Hz into the
//    default one if it is another, so that neither hears the other's tone. The probe plays 997 Hz.
//    Keep the tones on until the probe exits: a 440 Hz marker that stops makes the run inconclusive.
// 2. Run --list, then --engine INPUT_INDEX OUTPUT_INDEX SECONDS from a terminal. Do not confirm yet.
// 3. Start an observer in a separate process. Every 100 ms it should translate the
//    probe's process ID with kAudioHardwarePropertyTranslatePIDToProcessObject, read
//    kAudioProcessPropertyDevices in the input and the output scope, and log the time from
//    mach_absolute_time(), the devices and both system defaults. Keep that log private.
//    Expect the selected speaker in the input scope too. The probe ignores it there if it has no input channels.
// 4. Confirm the devices. Make one change per run, such as an unplug, at least 10 s before the end.
//    A session has moved to the default microphone 2 to 3 s after a loss.
// 5. Record the exit code and the verdict line, then compare the observer's log by host time.
// 6. For an unplug, repeat the same run with --stop-on-loss at the end of the command, which stops the
//    session when a selected device is gone. Compare the two runs: with the option, the observer should see
//    the session on no other device after the loss. The "stop_on_loss" line has the host times of the
//    signal, as it reached the probe, and of the completed stop. A "poll" signal means no listener came first.
//    With MAIN_DELAY the option also moves Core Audio's notifications off the blocked main run loop.
//
// Exit codes: 0 clean, 3 route lost, 4 unexpected switch (also after a loss), 5 inconclusive
// (also a loss without a completed stop under --stop-on-loss), 1 stopped before a verdict,
// 2 bad arguments. "sample-hal" and "devices" lines are device observations;
// "input_markers" and "input_channel" lines are what reached the tap. A marker never proves a route, and
// silence never proves that nothing was captured. The probe polls, so even a clean run can miss a shorter
// switch: the observer's log decides. One clean run does not qualify the microphone and speaker options.
// That remains in https://github.com/runboubou/boubou/issues/752.
#import <AVFoundation/AVFoundation.h>
#import <AudioToolbox/AudioToolbox.h>
#import <CoreAudio/CoreAudio.h>
#import <Foundation/Foundation.h>
#include <errno.h>
#include <fcntl.h>
#include <mach/mach_time.h>
#include <math.h>
#include <signal.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "audio_route_probe_checks.h"

static const AudioObjectPropertyAddress defaultInputAddress = {
    kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain
};
enum { InventoryLimit = 65536 };

static BOOL inventoryUInt32(AudioObjectID object, const AudioObjectPropertyAddress *address, UInt32 *value) {
    UInt32 size = sizeof *value;
    return AudioObjectGetPropertyData(object, address, 0, NULL, &size, value) == noErr &&
        size == sizeof *value;
}

// -1: unreadable, 0: no channels, 1: at least one channel. Never inspect a buffer's data pointer.
static int channelLayout(const AudioBufferList *list, UInt32 size) {
    const size_t header = offsetof(AudioBufferList, mBuffers);
    if (size < header || list->mNumberBuffers > (size - header) / sizeof(AudioBuffer)) return -1;
    const AudioBuffer *buffers = list->mBuffers;
    for (UInt32 i = 0; i < list->mNumberBuffers; i++) {
        if (buffers[i].mNumberChannels > 0) return 1;
    }
    return 0;
}

static int deviceChannels(AudioObjectID device, AudioObjectPropertyScope scope) {
    AudioObjectPropertyAddress address = {
        kAudioDevicePropertyStreamConfiguration, scope, kAudioObjectPropertyElementMain
    };
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(device, &address, 0, NULL, &size) != noErr ||
        size < offsetof(AudioBufferList, mBuffers) || size > InventoryLimit) return -1;
    NSMutableData *storage = [NSMutableData dataWithLength:size];
    if (AudioObjectGetPropertyData(device, &address, 0, NULL, &size, storage.mutableBytes) != noErr ||
        size > storage.length) return -1;
    return channelLayout(storage.bytes, size);
}

static _Atomic bool captureEnabled;

static const AudioObjectPropertyAddress aliveAddress = {
    kAudioDevicePropertyDeviceIsAlive, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain
};
static const AudioObjectPropertyAddress deviceListAddress = {
    kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain
};

// Marker strengths are accumulated, never audio samples. Use disposable tones only.
static void markerState(const struct probe_run *run) {
    double power440 = 0, power880 = 0;
    for (unsigned i = 0; i < run->channels; i++) {
        power440 += run->channel[i].power440;
        power880 += run->channel[i].power880;
    }
    printf("input_markers host_ticks=%llu buffers=%llu power440_sum=%.3g power880_sum=%.3g\n",
           (unsigned long long)mach_absolute_time(), (unsigned long long)run->buffers, power440, power880);
}

static enum probe_verdict report(const struct probe_run *run) {
    markerState(run);
    for (unsigned i = 0; i < run->channels; i++)
        printf("input_channel=%u marker=%s power440_sum=%.3g power880_sum=%.3g\n", i,
               probe_channel_name(&run->channel[i]), run->channel[i].power440, run->channel[i].power880);
    printf("devices input_lost=%d output_lost=%d census_changed=%d unreadable=%d"
           " session_input_seen=%d session_output_seen=%d session_input_other=%d session_output_other=%d"
           " session_input_left=%d session_output_left=%d readback_input_other=%d readback_output_other=%d\n",
           run->input_lost, run->output_lost, run->census_changed, run->unreadable,
           run->session_input_seen, run->session_output_seen, run->session_input_other, run->session_output_other,
           run->session_input_left, run->session_output_left, run->readback_input_other, run->readback_output_other);
    if (run->stop_on_loss)
        printf("stop_on_loss signal=%s signal_host_ticks=%llu stopped_host_ticks=%llu\n", probe_signal_name(run->stop.signal),
               (unsigned long long)run->stop.signal_ticks, (unsigned long long)run->stop.stopped_ticks);
    enum probe_verdict verdict = probe_verdict(run);
    printf("verdict=%s input_stalled=%d marker_lost=%d\n", probe_verdict_name(verdict), run->input_stalled, run->marker_lost);
    fflush(stdout);
    return verdict;
}

static void usage(void) {
    fprintf(stderr,
        "Usage: audio-route-probe --help | --list | --engine INPUT_INDEX OUTPUT_INDEX SECONDS [MAIN_DELAY] [--stop-on-loss] | --raw INPUT_INDEX OUTPUT_INDEX\n"
        "Indices are ephemeral. Confirm the selected devices on the controlling terminal in this invocation.\n"
        "--engine requests microphone permission, captures and discards input, and plays a synthetic tone.\n"
        "MAIN_DELAY blocks the main queue for up to SECONDS after playback starts; use independent monitors.\n"
        "--stop-on-loss stops the engine once when a selected device is gone, then samples devices until SECONDS end.\n"
        "Compare one run without and one with it per unplug, both watched by an independent observer.\n"
        "Play a 440 Hz tone into the selected input only and an 880 Hz tone into another input only.\n"
        "--engine exits 0 clean, 3 route lost, 4 unexpected switch, 5 inconclusive, 1 stopped before a verdict, 2 bad arguments.\n"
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
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &deviceListAddress, 0, NULL, &size) != noErr ||
        size > InventoryLimit || size % sizeof(AudioDeviceID)) return nil;
    NSMutableData *data = [NSMutableData dataWithLength:size];
    if (size && (AudioObjectGetPropertyData(kAudioObjectSystemObject, &deviceListAddress, 0, NULL, &size, data.mutableBytes) != noErr ||
                 size > data.length || size % sizeof(AudioDeviceID))) return nil;
    const AudioDeviceID *ids = data.bytes;
    NSMutableData *census = [NSMutableData data];
    for (NSUInteger i = 0; i < size / sizeof *ids; i++)
        if (!privateAggregate(ids[i])) [census appendBytes:&ids[i] length:sizeof ids[i]];
    return census;
}

// -1: unreadable, 0: gone, 1: alive.
static int deviceAlive(AudioDeviceID id) {
    UInt32 alive = 0, size = sizeof alive;
    OSStatus status = AudioObjectGetPropertyData(id, &aliveAddress, 0, NULL, &size, &alive);
    if (status == kAudioHardwareBadObjectError || status == kAudioHardwareBadDeviceError) return 0;
    return status == noErr && size == sizeof alive ? alive != 0 : -1;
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

// The devices that Core Audio says this process is running, apart from the unit readback and the tap.
// nil before macOS 14 or when unreadable.
static NSData *sessionDevices(AudioObjectPropertyScope scope) {
    const AudioObjectPropertyAddress processAddress = { kAudioHardwarePropertyTranslatePIDToProcessObject, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
    const AudioObjectPropertyAddress devicesAddress = { kAudioProcessPropertyDevices, scope, kAudioObjectPropertyElementMain };
    pid_t pid = getpid();
    AudioObjectID process = kAudioObjectUnknown, ids[64];
    UInt32 size = sizeof process;
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &processAddress, sizeof pid, &pid, &size, &process) != noErr ||
        size != sizeof process || process == kAudioObjectUnknown) return nil;
    size = sizeof ids;
    if (AudioObjectGetPropertyData(process, &devicesAddress, 0, NULL, &size, ids) != noErr ||
        size > sizeof ids || size % sizeof *ids) return nil;
    return [NSData dataWithBytes:ids length:size];
}

static NSData *unitDevice(AudioUnit unit, AudioUnitElement element) {
    AudioDeviceID id = kAudioObjectUnknown;
    UInt32 size = sizeof id;
    if (!unit || AudioUnitGetProperty(unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, element, &id, &size) != noErr ||
        size != sizeof id) return nil;
    return [NSData dataWithBytes:&id length:size];
}

// Read the census after the devices, so that a private aggregate that just went away is not a route.
static struct probe_use useOf(NSData *used, AudioDeviceID selected, AudioDeviceID outputOnly, NSData *census) {
    struct probe_use use = { .readable = used != nil };
    const AudioDeviceID *ids = used.bytes;
    for (NSUInteger i = 0; i < used.length / sizeof *ids; i++)
        probe_use_add(&use, ids[i], selected, outputOnly, indexOf(census, ids[i]) >= 0);
    return use;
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

// -1: unreadable, 0: stopped, 1: running.
static int unitRunning(AudioUnit unit) {
    UInt32 running = 0, size = sizeof running;
    if (!unit || AudioUnitGetProperty(unit, kAudioOutputUnitProperty_IsRunning, kAudioUnitScope_Global, 0, &running, &size) != noErr) return -1;
    return size == sizeof running ? running != 0 : -1;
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

static int engineProbe(AudioDeviceID inputID, AudioDeviceID outputID, NSData *snapshot, unsigned long seconds, unsigned long delay, BOOL stopOnLoss) {
    dispatch_semaphore_t permission = dispatch_semaphore_create(0);
    __block BOOL granted = NO;
    [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(BOOL allowed) {
        granted = allowed;
        dispatch_semaphore_signal(permission);
    }];
    dispatch_semaphore_wait(permission, DISPATCH_TIME_FOREVER);
    if (!granted) { fprintf(stderr, "microphone permission denied\n"); return 1; }
    if (!sameCensus(snapshot)) { fprintf(stderr, "device census changed\n"); return 1; }
    // Read before voice processing, which gives the selected output an input stream in this process.
    AudioDeviceID outputOnly = probe_output_only(outputID, deviceChannels(outputID, kAudioDevicePropertyScopeInput));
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
    if (format.sampleRate <= 0 || !format.channelCount || format.channelCount > PROBE_CHANNELS) { fprintf(stderr, "invalid input format\n"); return 1; }
    // The voice-processing input can have many more channels than the output.
    AVAudioFormat *outputFormat = [engine.outputNode inputFormatForBus:0];
    if (outputFormat.sampleRate <= 0 || !outputFormat.channelCount) { fprintf(stderr, "invalid output format\n"); return 1; }
    AVAudioFormat *markerFormat = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:format.sampleRate channels:outputFormat.channelCount];
    if (!markerFormat) { fprintf(stderr, "invalid marker format\n"); return 1; }
    AVAudioPlayerNode *player = [[AVAudioPlayerNode alloc] init];
    [engine attachNode:player];
    [engine connect:player to:engine.mainMixerNode format:markerFormat];
    [engine connect:engine.mainMixerNode to:engine.outputNode format:outputFormat];
    // Only the sampler queue touches the run. The tap and the queue that owns the engine send it what they saw.
    dispatch_queue_t sampler = dispatch_queue_create("audio-route-probe.sampler", DISPATCH_QUEUE_SERIAL);
    __block struct probe_run run = { .stop_on_loss = stopOnLoss };
    [engine.inputNode installTapOnBus:0 bufferSize:1024 format:nil block:^(AVAudioPCMBuffer *buffer, AVAudioTime *when) {
        (void)when;
        if (!atomic_load_explicit(&captureEnabled, memory_order_acquire)) return;
        float *const *samples = buffer.floatChannelData;
        AVAudioFrameCount frames = buffer.frameLength;
        double rate = buffer.format.sampleRate;
        if (!samples || !frames || rate <= 0) return;
        struct probe_buffer heard = { .channels = MIN(buffer.format.channelCount, (AVAudioChannelCount)PROBE_CHANNELS),
                                      .frames = frames, .seconds = frames / rate };
        for (AVAudioFrameCount i = 0; i < frames; i++) {
            double phase = 2.0 * M_PI * i / rate;
            double cos440 = cos(440 * phase), sin440 = sin(440 * phase), cos880 = cos(880 * phase), sin880 = sin(880 * phase);
            for (unsigned channel = 0; channel < heard.channels; channel++) {
                double sample = samples[channel][i * buffer.stride];
                struct probe_tones *tones = &heard.tones[channel];
                tones->energy += sample * sample;
                tones->cos440 += sample * cos440; tones->sin440 += sample * sin440;
                tones->cos880 += sample * cos880; tones->sin880 += sample * sin880;
            }
        }
        dispatch_async(sampler, ^{ probe_hear(&run, &heard); });
    }];
    // The main queue owns the engine. With --stop-on-loss it hands it to this queue once playback has started,
    // so that a blocked main queue cannot delay the stop. Apple does not document AVAudioEngine as thread-safe.
    dispatch_queue_t owner = stopOnLoss ? dispatch_queue_create("audio-route-probe.engine", DISPATCH_QUEUE_SERIAL) : nil;
    // A notification must both originate and be read back in the running generation, never across a phase boundary.
    __block _Atomic uint64_t runningGeneration = 0;
    id observer = [[NSNotificationCenter defaultCenter] addObserverForName:AVAudioEngineConfigurationChangeNotification object:engine queue:nil usingBlock:^(NSNotification *note) {
        (void)note;
        uint64_t posted = mach_absolute_time();
        uint64_t generation = atomic_load_explicit(&runningGeneration, memory_order_acquire);
        dispatch_async(sampler, ^{
            printf("notification posting_host_ticks=%llu\n", (unsigned long long)posted);
            fflush(stdout);
        });
        dispatch_async(owner ?: dispatch_get_main_queue(), ^{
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
    // Runs only on the owner queue. Clearing the generation keeps later blocks away from the stopped engine.
    __block struct probe_stop stop = {0};
    void (^stopIfLost)(enum probe_signal) = ^(enum probe_signal signal) {
        if (!atomic_load_explicit(&runningGeneration, memory_order_acquire)) return;
        uint64_t ticks = mach_absolute_time();
        int inputAlive = deviceAlive(inputID), outputAlive = deviceAlive(outputID);
        NSData *census = inputAlive && outputAlive ? devices() : nil;
        if (!probe_stop_begin(&stop, signal, probe_lost(inputAlive, census != nil, indexOf(census, inputID) >= 0),
                              probe_lost(outputAlive, census != nil, indexOf(census, outputID) >= 0), ticks)) return;
        struct probe_stop begun = stop;
        dispatch_async(sampler, ^{ probe_note_stop(&run, begun); });
        atomic_store_explicit(&runningGeneration, 0, memory_order_release);
        atomic_store_explicit(&captureEnabled, false, memory_order_release);
        [engine stop];
        uint64_t stopped = mach_absolute_time();
        BOOL running = engine.running;
        int inputUnit = unitRunning(engine.inputNode.audioUnit), outputUnit = unitRunning(engine.outputNode.audioUnit);
        printf("stop_state engine_running=%d input_unit_running=%d output_unit_running=%d\n", running, inputUnit, outputUnit);
        probe_stop_end(&stop, running, inputUnit, outputUnit, stopped);
        struct probe_stop ended = stop;
        dispatch_async(sampler, ^{ probe_note_stop(&run, ended); });
    };
    dispatch_source_t timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, sampler);
    dispatch_source_set_timer(timer, DISPATCH_TIME_NOW, PROBE_SAMPLE_MS * NSEC_PER_MSEC, 10 * NSEC_PER_MSEC);
    // The main queue may be deliberately blocked: sample HAL only here.
    dispatch_source_set_event_handler(timer, ^{
        NSData *inputs = sessionDevices(kAudioObjectPropertyScopeInput), *outputs = sessionDevices(kAudioObjectPropertyScopeOutput);
        NSData *census = devices();
        struct probe_sample sample = {
            .census_read = census != nil, .census_same = [snapshot isEqual:census],
            .input_present = indexOf(census, inputID) >= 0, .output_present = indexOf(census, outputID) >= 0,
            .input = useOf(inputs, inputID, outputOnly, census),
            .output = useOf(outputs, outputID, kAudioObjectUnknown, census),
        };
        probe_observe(&run, sample);
        if (owner && census && !(sample.input_present && sample.output_present))
            dispatch_async(owner, ^{ stopIfLost(PROBE_POLL); });
        printf("sample-hal host_ticks=%llu census_same=%d input_present=%d output_present=%d"
               " session_input_selected=%d session_input_other=%d session_output_selected=%d session_output_other=%d\n",
               (unsigned long long)mach_absolute_time(), sample.census_same, sample.input_present, sample.output_present,
               sample.input.selected, sample.input.other, sample.output.selected, sample.output.other);
        markerState(&run);
        fflush(stdout);
    });
    dispatch_semaphore_t cancelled = dispatch_semaphore_create(0);
    dispatch_source_set_cancel_handler(timer, ^{ dispatch_semaphore_signal(cancelled); });
    dispatch_resume(timer);
    atomic_store_explicit(&runningGeneration, 1, memory_order_release);
    AudioObjectPropertyListenerBlock aliveListener = ^(UInt32 count, const AudioObjectPropertyAddress *addresses) {
        (void)count; (void)addresses;
        stopIfLost(PROBE_DEVICE_ALIVE);
    };
    AudioObjectPropertyListenerBlock listListener = ^(UInt32 count, const AudioObjectPropertyAddress *addresses) {
        (void)count; (void)addresses;
        stopIfLost(PROBE_DEVICE_LIST);
    };
    if (owner) {
        OSStatus a = AudioObjectAddPropertyListenerBlock(inputID, &aliveAddress, owner, aliveListener);
        OSStatus b = AudioObjectAddPropertyListenerBlock(outputID, &aliveAddress, owner, aliveListener);
        OSStatus c = AudioObjectAddPropertyListenerBlock(kAudioObjectSystemObject, &deviceListAddress, owner, listListener);
        printf("listeners input_status=%d output_status=%d list_status=%d\n", (int)a, (int)b, (int)c);
        // A loss from before the listeners is not announced again.
        dispatch_async(owner, ^{ stopIfLost(PROBE_POLL); });
    }
    void (^onEngine)(dispatch_block_t) = ^(dispatch_block_t work) {
        if (owner) dispatch_async(owner, work); else work();
    };
    void (^readBack)(void) = ^{
        if (!atomic_load_explicit(&runningGeneration, memory_order_acquire)) return;
        NSData *input = unitDevice(engine.inputNode.audioUnit, 1), *output = unitDevice(engine.outputNode.audioUnit, 0);
        NSData *census = devices();
        struct probe_use inputUse = useOf(input, inputID, kAudioObjectUnknown, census);
        struct probe_use outputUse = useOf(output, outputID, kAudioObjectUnknown, census);
        dispatch_async(sampler, ^{ probe_read_back(&run, inputUse, outputUse); });
    };
    NSDate *until = [NSDate dateWithTimeIntervalSinceNow:(NSTimeInterval)seconds];
    if (delay) [NSThread sleepForTimeInterval:(NSTimeInterval)delay];
    while (until.timeIntervalSinceNow > 0) {
        [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.25]];
        onEngine(readBack);
    }
    onEngine(readBack);
    onEngine(^{ atomic_store_explicit(&runningGeneration, 0, memory_order_release); });
    dispatch_source_cancel(timer);
    [[NSNotificationCenter defaultCenter] removeObserver:observer];
    dispatch_semaphore_wait(cancelled, DISPATCH_TIME_FOREVER);
    dispatch_sync(sampler, ^{});
    dispatch_semaphore_t finished = dispatch_semaphore_create(0);
    onEngine(^{
        if (owner) {
            AudioObjectRemovePropertyListenerBlock(inputID, &aliveAddress, owner, aliveListener);
            AudioObjectRemovePropertyListenerBlock(outputID, &aliveAddress, owner, aliveListener);
            AudioObjectRemovePropertyListenerBlock(kAudioObjectSystemObject, &deviceListAddress, owner, listListener);
        }
        graphState("steady-end", engine, snapshot);
        atomic_store_explicit(&captureEnabled, false, memory_order_release);
        [player stop];
        if (!stop.stopped_ticks) [engine stop];
        [engine.inputNode removeTapOnBus:0];
        dispatch_semaphore_signal(finished);
    });
    BOOL stuck = dispatch_semaphore_wait(finished, dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_SEC)) != 0;
    // A tap callback already in flight may still queue its buffer, so decide on the sampler queue.
    __block enum probe_verdict verdict;
    dispatch_sync(sampler, ^{ verdict = report(&run); });
    if (stuck) {
        // Normal exit handlers could wait for the same call.
        fprintf(stderr, "engine calls did not return\n");
        _exit(verdict == PROBE_CLEAN ? 1 : verdict);
    }
    return verdict;
}

// Apple's headers say that the HAL attaches its notifications to the main run loop, and that NULL
// gives them a thread of their own. MAIN_DELAY blocks that run loop.
static void moveNotificationsOffMain(void) {
    const AudioObjectPropertyAddress address = { kAudioHardwarePropertyRunLoop, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
    CFRunLoopRef none = NULL;
    OSStatus status = AudioObjectSetPropertyData(kAudioObjectSystemObject, &address, 0, NULL, sizeof none, &none);
    printf("notification_thread status=%d\n", (int)status);
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        if (argc == 2 && !strcmp(argv[1], "--help")) { usage(); return 0; }
        BOOL list = argc == 2 && !strcmp(argv[1], "--list");
        BOOL raw = argc == 4 && !strcmp(argv[1], "--raw");
        BOOL stopOnLoss = argc > 2 && !strcmp(argv[1], "--engine") && !strcmp(argv[argc - 1], "--stop-on-loss");
        if (stopOnLoss) argc--;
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
        if (stopOnLoss && delay) moveNotificationsOffMain();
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
        return raw ? rawProbe(ids[input], ids[output], snapshot) : engineProbe(ids[input], ids[output], snapshot, seconds, delay, stopOnLoss);
    }
}
