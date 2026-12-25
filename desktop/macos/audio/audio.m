#import <AVFoundation/AVFoundation.h>
#import <CoreAudio/CoreAudio.h>
#import <Foundation/Foundation.h>
#include <errno.h>
#include <mach/mach_time.h>
#include <math.h>
#include <signal.h>
#include <stdatomic.h>
#include <stddef.h>
#include <string.h>
#include <unistd.h>

// Private pipe protocol: byte kind, UInt32 LE payload length, then payload.
// Commands: 1 playback (UInt64 epoch + PCM16/24k), 2 clear (epoch), 3 quit, 4 end of a reply (epoch).
// Events: 1 ready, 2 capture (UInt64 host ticks + flags + PCM16/16k),
// 3 played (epoch + count), 4 error, 5 clear applied (epoch + samples that had not played),
// 6 route discontinuity (epoch + discarded playback count), 7 device inventory (JSON, --devices only),
// 8 silence inside a reply (epoch + missing samples), before the buffer that came too late is played.
enum { SPEECH_PRESENT = 1, SPEECH_UNAVAILABLE = 2, PLAYBACK_QUEUED = 4 };

typedef struct {
    int16_t samples[320];
    size_t count;
    uint64_t hostTime;
    uint8_t flags;
} CaptureChunk;

static const AudioObjectPropertyAddress defaultInputAddress = {
    kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain
};
static const AudioObjectPropertyAddress voiceEnableAddress = {
    kAudioDevicePropertyVoiceActivityDetectionEnable, kAudioDevicePropertyScopeInput, kAudioObjectPropertyElementMain
};
static const AudioObjectPropertyAddress voiceStateAddress = {
    kAudioDevicePropertyVoiceActivityDetectionState, kAudioDevicePropertyScopeInput, kAudioObjectPropertyElementMain
};
static const NSUInteger recoveryAttempts = 8;

static NSData *packet(uint8_t kind, NSData *payload) {
    NSMutableData *data = [NSMutableData dataWithBytes:&kind length:1];
    uint32_t length = CFSwapInt32HostToLittle((uint32_t)payload.length);
    [data appendBytes:&length length:4];
    if (payload) [data appendData:payload];
    return data;
}

static BOOL writeData(NSData *data) {
    const uint8_t *bytes = data.bytes;
    size_t offset = 0;
    while (offset < data.length) {
        ssize_t written = write(STDOUT_FILENO, bytes + offset, data.length - offset);
        if (written < 0 && errno == EINTR) continue;
        if (written <= 0) return NO;
        offset += (size_t)written;
    }
    return YES;
}

// The one-shot inventory only reads HAL properties. It does not construct an AudioHost.
enum { InventoryEvent = 7, InventoryLimit = 65536, InventoryTextLimit = 1024 };

static BOOL inventoryUInt32(AudioObjectID object, const AudioObjectPropertyAddress *address, UInt32 *value) {
    UInt32 size = sizeof *value;
    return AudioObjectGetPropertyData(object, address, 0, NULL, &size, value) == noErr &&
        size == sizeof *value;
}

static NSString *inventoryString(AudioObjectID device, AudioObjectPropertySelector selector) {
    AudioObjectPropertyAddress address = {
        selector, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain
    };
    CFStringRef value = NULL;
    UInt32 size = sizeof value;
    if (AudioObjectGetPropertyData(device, &address, 0, NULL, &size, &value) != noErr) return nil;
    NSString *text = CFBridgingRelease(value);
    if (size != sizeof value || text.length == 0 || text.length > InventoryTextLimit) return nil;
    NSUInteger bytes = [text lengthOfBytesUsingEncoding:NSUTF8StringEncoding];
    return bytes > 0 && bytes <= InventoryTextLimit ? text : nil;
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

static int writeInventory(void) {
    const AudioObjectPropertyAddress devicesAddress = {
        kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain
    };
    const AudioObjectPropertyAddress defaultOutputAddress = {
        kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain
    };
    const AudioObjectPropertyAddress aliveAddress = {
        kAudioDevicePropertyDeviceIsAlive, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain
    };
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &devicesAddress, 0, NULL, &size) != noErr ||
        size > InventoryLimit || size % sizeof(AudioObjectID) != 0) return 1;
    NSMutableData *ids = [NSMutableData dataWithLength:size];
    if (size != 0 &&
        (AudioObjectGetPropertyData(kAudioObjectSystemObject, &devicesAddress, 0, NULL, &size, ids.mutableBytes) != noErr ||
         size > ids.length || size % sizeof(AudioObjectID) != 0)) return 1;

    UInt32 inputID, outputID;
    NSString *defaultInput = inventoryUInt32(kAudioObjectSystemObject, &defaultInputAddress, &inputID)
        ? [@(inputID) stringValue] : @"null";
    NSString *defaultOutput = inventoryUInt32(kAudioObjectSystemObject, &defaultOutputAddress, &outputID)
        ? [@(outputID) stringValue] : @"null";

    NSMutableData *payload = [NSMutableData data];
    const char opening[] = "{\"devices\":[";
    [payload appendBytes:opening length:sizeof opening - 1];
    const AudioObjectID *devices = ids.bytes;
    unsigned unavailable = 0;
    BOOL truncated = NO;
    BOOL comma = NO;
    // Keep room for the closing bracket and scalar metadata, including full 32-bit IDs.
    const NSUInteger trailerLimit = 128;
    for (size_t i = 0; i < size / sizeof(AudioObjectID); i++) {
        @autoreleasepool {
            AudioObjectID device = devices[i];
            UInt32 alive;
            if (device == kAudioObjectUnknown || !inventoryUInt32(device, &aliveAddress, &alive) || !alive) {
                unavailable++;
                continue;
            }

            int input = deviceChannels(device, kAudioDevicePropertyScopeInput);
            int output = deviceChannels(device, kAudioDevicePropertyScopeOutput);
            if (input <= 0 && output <= 0) {
                if (input < 0 || output < 0) unavailable++;
                continue;
            }

            NSString *uid = inventoryString(device, kAudioDevicePropertyDeviceUID);
            NSString *name = inventoryString(device, kAudioObjectPropertyName);
            if (!uid || !name) {
                unavailable++;
                continue;
            }
            NSData *row = [NSJSONSerialization dataWithJSONObject:@{
                @"id": @(device), @"uid": uid, @"name": name,
                @"input": input < 0 ? (id)[NSNull null] : (input ? @YES : @NO),
                @"output": output < 0 ? (id)[NSNull null] : (output ? @YES : @NO)
            } options:0 error:NULL];
            if (!row) {
                unavailable++;
                continue;
            }
            if (payload.length + comma + row.length + trailerLimit > InventoryLimit) {
                truncated = YES;
                break;
            }
            if (comma) [payload appendBytes:"," length:1];
            [payload appendData:row];
            comma = YES;
        }
    }

    NSString *trailer = [NSString stringWithFormat:
        @"],\"default_input\":%@,\"default_output\":%@,\"unavailable\":%u,\"truncated\":%@}",
        defaultInput, defaultOutput, unavailable, truncated ? @"true" : @"false"];
    [payload appendData:[trailer dataUsingEncoding:NSUTF8StringEncoding]];
    return payload.length <= InventoryLimit && writeData(packet(InventoryEvent, payload)) ? 0 : 1;
}

static NSData *readExactly(size_t count, BOOL *eof, NSString **error) {
    NSMutableData *data = [NSMutableData dataWithLength:count];
    size_t offset = 0;
    while (offset < count) {
        ssize_t received = read(STDIN_FILENO, (uint8_t *)data.mutableBytes + offset, count - offset);
        if (received < 0 && errno == EINTR) continue;
        if (received <= 0) {
            *eof = offset == 0 && received == 0;
            if (!*eof) *error = @"Audio command ended mid-packet";
            return nil;
        }
        offset += (size_t)received;
    }
    return data;
}

static uint64_t readU64(NSData *data, size_t offset) {
    uint64_t value;
    memcpy(&value, (const uint8_t *)data.bytes + offset, sizeof value);
    return CFSwapInt64LittleToHost(value);
}

static NSError *audioError(NSString *description) {
    return [NSError errorWithDomain:@"BoubouAudio" code:1 userInfo:@{NSLocalizedDescriptionKey: description}];
}

@interface AudioHost : NSObject {
    AVAudioEngine *_captureEngine; // protected by lock; only this graph may emit capture
    _Atomic(uint32_t) _nearEndSpeech;
    _Atomic(BOOL) _playbackQueued;
    double _hostTicksPerSecond;
    AudioDeviceID _voiceDevice;
    UInt32 _originalVoiceDetection;
    BOOL _voiceDetectionChanged;
    uint64_t _voiceGeneration;
    BOOL _tapInstalled;
    BOOL _stopped;
    BOOL _recovering;
    AVAudioFramePosition _scheduledEnd; // where the last buffer ends, in 24 kHz player time
    BOOL _replying; // more of the reply can follow that buffer
    dispatch_block_t _deferredCommand;
    dispatch_queue_t _voiceQueue;
    AudioObjectPropertyListenerBlock _voiceListener;
}
@property (strong) AVAudioEngine *engine;
@property (strong) AVAudioPlayerNode *player;
@property (strong) AVAudioFormat *playFormat;
@property (strong) NSLock *lock;
@property (strong) NSMutableArray<NSData *> *events;
@property (copy) NSString *failure;
@property (strong) dispatch_source_t writer;
@property (strong) id observer;
@property uint64_t epoch;
@property NSUInteger queuedSamples;
@property BOOL manualRecording;
- (BOOL)start:(NSError **)error;
- (void)activateGraph;
- (void)startVoiceDetectionOnDevice:(AudioDeviceID)device;
- (void)stopVoiceDetection;
- (void)removeGraph;
- (void)recoverGraph:(AVAudioEngine *)engine;
- (void)retryGraph:(NSUInteger)attempts;
- (void)afterRecovery:(dispatch_block_t)command;
- (void)startWriter;
- (void)fail:(NSString *)message;
- (void)finishWithStatus:(int)status;
- (BOOL)playback:(NSData *)payload error:(NSError **)error;
- (BOOL)clear:(NSData *)payload error:(NSError **)error;
- (BOOL)finish:(NSData *)payload error:(NSError **)error;
- (void)stop;
@end

@implementation AudioHost
- (instancetype)init {
    self = [super init];
    if (self) {
        _engine = [AVAudioEngine new];
        _player = [AVAudioPlayerNode new];
        _lock = [NSLock new];
        _events = [NSMutableArray new];
        _playFormat = [[AVAudioFormat alloc] initWithCommonFormat:AVAudioPCMFormatFloat32 sampleRate:24000 channels:1 interleaved:NO];
        mach_timebase_info_data_t timebase;
        mach_timebase_info(&timebase);
        _hostTicksPerSecond = 1e9 * timebase.denom / timebase.numer;
        atomic_init(&_nearEndSpeech, 0);
        atomic_init(&_playbackQueued, NO);
    }
    return self;
}

- (void)fail:(NSString *)message {
    [self.lock lock];
    if (!self.failure) self.failure = message;
    [self.lock unlock];
}

- (void)appendEvent:(uint8_t)kind payload:(NSData *)payload {
    if (self.events.count < 128) {
        [self.events addObject:packet(kind, payload)];
    } else if (!self.failure) {
        self.failure = @"Audio event delivery fell behind. Please restart Boubou.";
    }
}

- (void)emit:(uint8_t)kind payload:(NSData *)payload {
    [self.lock lock];
    [self appendEvent:kind payload:payload];
    [self.lock unlock];
}

- (void)emitCapture:(NSData *)payload from:(AVAudioEngine *)engine {
    [self.lock lock];
    // Keep this check and the event append under the route-boundary lock.
    if (engine && engine == _captureEngine) [self appendEvent:2 payload:payload];
    [self.lock unlock];
}

- (void)failCapture:(NSString *)message from:(AVAudioEngine *)engine {
    [self.lock lock];
    if (engine && engine == _captureEngine && !self.failure) self.failure = message;
    [self.lock unlock];
}

- (BOOL)acceptsCaptureFrom:(AVAudioEngine *)engine {
    [self.lock lock];
    BOOL active = engine && engine == _captureEngine;
    [self.lock unlock];
    return active;
}

- (uint8_t)captureFlags {
    return (uint8_t)atomic_load_explicit(&_nearEndSpeech, memory_order_relaxed) |
        (atomic_load_explicit(&_playbackQueued, memory_order_relaxed) ? PLAYBACK_QUEUED : 0);
}

- (void)updateVoiceDetectionOnDevice:(AudioDeviceID)device generation:(uint64_t)generation {
    if (generation != _voiceGeneration) return;
    UInt32 state = 0;
    UInt32 size = sizeof state;
    OSStatus status = AudioObjectGetPropertyData(device, &voiceStateAddress, 0, NULL, &size, &state);
    uint32_t flags = status == noErr && size == sizeof state ? (state ? SPEECH_PRESENT : 0) : SPEECH_UNAVAILABLE;
    atomic_store_explicit(&_nearEndSpeech, flags, memory_order_relaxed);
}

- (void)startVoiceDetectionOnDevice:(AudioDeviceID)device {
    atomic_store_explicit(&_nearEndSpeech, self.manualRecording ? 0 : SPEECH_UNAVAILABLE, memory_order_relaxed);
    if (self.manualRecording || device == kAudioObjectUnknown) return;
    _voiceDevice = device;
    if (!AudioObjectHasProperty(device, &voiceEnableAddress) || !AudioObjectHasProperty(device, &voiceStateAddress)) return;
    UInt32 size = sizeof _originalVoiceDetection;
    OSStatus status = AudioObjectGetPropertyData(device, &voiceEnableAddress, 0, NULL, &size, &_originalVoiceDetection);
    if (status != noErr || size != sizeof _originalVoiceDetection) return;
    if (_originalVoiceDetection == 0) {
        UInt32 enabled = 1;
        status = AudioObjectSetPropertyData(device, &voiceEnableAddress, 0, NULL, sizeof enabled, &enabled);
        if (status != noErr) return;
        _voiceDetectionChanged = YES;
    }
    if (!_voiceQueue) _voiceQueue = dispatch_queue_create("ai.entropy.boubou.audio.voice-activity", DISPATCH_QUEUE_SERIAL);
    uint64_t generation = _voiceGeneration;
    __weak AudioHost *weakSelf = self;
    _voiceListener = ^(UInt32 count, const AudioObjectPropertyAddress *addresses) {
        [weakSelf updateVoiceDetectionOnDevice:device generation:generation];
    };
    status = AudioObjectAddPropertyListenerBlock(device, &voiceStateAddress, _voiceQueue, _voiceListener);
    if (status != noErr) {
        _voiceListener = nil;
        [self stopVoiceDetection];
        return;
    }
    dispatch_sync(_voiceQueue, ^{ [self updateVoiceDetectionOnDevice:device generation:generation]; });
}

- (BOOL)start:(NSError **)error {
    AVAudioInputNode *input = self.engine.inputNode;
    NSError *voiceError = nil;
    if (![input setVoiceProcessingEnabled:YES error:&voiceError]) {
        *error = audioError([NSString stringWithFormat:@"Could not enable echo cancellation: %@", voiceError.localizedDescription]);
        return NO;
    }
    input.voiceProcessingBypassed = NO;
    AVAudioFormat *inputFormat = [input outputFormatForBus:0];
    if (inputFormat.sampleRate <= 0 || inputFormat.channelCount == 0 || [self.engine.outputNode inputFormatForBus:0].sampleRate <= 0) {
        *error = audioError(@"No working microphone or speaker. Connect an audio device and retry.");
        return NO;
    }
    AVAudioFormat *target = [[AVAudioFormat alloc] initWithCommonFormat:AVAudioPCMFormatFloat32 sampleRate:16000 channels:1 interleaved:NO];
    AVAudioConverter *converter = [[AVAudioConverter alloc] initFromFormat:inputFormat toFormat:target];
    if (!converter) {
        *error = audioError(@"Cannot convert this microphone's audio to 16 kHz.");
        return NO;
    }
    converter.channelMap = @[@0];
    [self.engine attachNode:self.player];
    [self.engine connect:self.player to:self.engine.mainMixerNode format:self.playFormat];
    // VoiceProcessingIO requires matching client-side input/output formats.
    // Let the mixer convert model speech (24 kHz) to the negotiated duplex format;
    // otherwise the implicit mixer connection adopts 24 kHz and fails with -10875.
    [self.engine connect:self.engine.mainMixerNode to:self.engine.outputNode format:inputFormat];
    __weak AudioHost *weakSelf = self;
    __weak AVAudioEngine *weakEngine = self.engine;
    __block CaptureChunk chunk = {0};
    // nil lets the voice-processing node negotiate its own hardware format.
    [input installTapOnBus:0 bufferSize:1024 format:nil block:^(AVAudioPCMBuffer *buffer, AVAudioTime *when) {
        @autoreleasepool {
            AudioHost *host = weakSelf;
            AVAudioEngine *engine = weakEngine;
            if (![host acceptsCaptureFrom:engine]) return;
            uint8_t flags = [host captureFlags];
            if (!when.isHostTimeValid) {
                [host failCapture:@"The microphone did not provide a capture timestamp." from:engine];
                return;
            }
            AVAudioFrameCount capacity = (AVAudioFrameCount)ceil(buffer.frameLength * 16000.0 / inputFormat.sampleRate) + 32;
            AVAudioPCMBuffer *converted = [[AVAudioPCMBuffer alloc] initWithPCMFormat:target frameCapacity:capacity];
            if (!converted) { [host failCapture:@"Could not allocate the microphone conversion buffer." from:engine]; return; }
            __block BOOL supplied = NO;
            NSError *conversionError = nil;
            AVAudioConverterOutputStatus status = [converter convertToBuffer:converted error:&conversionError withInputFromBlock:^AVAudioBuffer *(AVAudioPacketCount requested, AVAudioConverterInputStatus *state) {
                if (supplied) { *state = AVAudioConverterInputStatus_NoDataNow; return nil; }
                supplied = YES;
                *state = AVAudioConverterInputStatus_HaveData;
                return buffer;
            }];
            if (status == AVAudioConverterOutputStatus_Error || !converted.floatChannelData) {
                [host failCapture:[NSString stringWithFormat:@"Microphone conversion failed: %@", conversionError.localizedDescription ?: @"unknown error"] from:engine];
                return;
            }
            float *samples = converted.floatChannelData[0];
            for (AVAudioFrameCount index = 0; index < converted.frameLength; index++) {
                if (chunk.count == 0) {
                    chunk.hostTime = when.hostTime + (uint64_t)llround(index * host->_hostTicksPerSecond / 16000.0);
                    chunk.flags = flags;
                } else {
                    chunk.flags |= flags;
                }
                float value = isfinite(samples[index]) ? samples[index] : 0;
                int16_t pcm = (int16_t)fmaxf(-32768, fminf(32767, roundf(value * 32768)));
                chunk.samples[chunk.count++] = CFSwapInt16HostToLittle(pcm);
                if (chunk.count == 320) {
                    uint64_t timestamp = CFSwapInt64HostToLittle(chunk.hostTime);
                    NSMutableData *frame = [NSMutableData dataWithCapacity:8 + 1 + sizeof chunk.samples];
                    [frame appendBytes:&timestamp length:sizeof timestamp];
                    [frame appendBytes:&chunk.flags length:1];
                    [frame appendBytes:chunk.samples length:sizeof chunk.samples];
                    [host emitCapture:frame from:engine];
                    chunk.count = 0;
                }
            }
        }
    }];
    _tapInstalled = YES;
    [self.engine prepare];
    NSError *startError = nil;
    if (![self.engine startAndReturnError:&startError]) {
        *error = audioError([NSString stringWithFormat:@"Could not start microphone and speaker (input %@, output %@): %@", inputFormat, [self.engine.outputNode inputFormatForBus:0], startError.localizedDescription]);
        return NO;
    }
    AudioDeviceID device = kAudioObjectUnknown;
    UInt32 size = sizeof device;
    if (!self.manualRecording &&
        (AudioObjectGetPropertyData(kAudioObjectSystemObject, &defaultInputAddress, 0, NULL, &size, &device) != noErr ||
         size != sizeof device)) {
        device = kAudioObjectUnknown;
    }
    [self startVoiceDetectionOnDevice:device];
    if (!self.engine.isRunning) {
        *error = audioError(@"The audio devices changed while they were starting.");
        return NO;
    }
    [self activateGraph];
    return YES;
}

- (void)activateGraph {
    [self.player play];
    __weak AudioHost *weakSelf = self;
    self.observer = [[NSNotificationCenter defaultCenter] addObserverForName:AVAudioEngineConfigurationChangeNotification object:self.engine queue:nil usingBlock:^(NSNotification *notification) {
        // Never tear down an engine on its notification callback queue.
        AVAudioEngine *engine = notification.object;
        dispatch_async(dispatch_get_main_queue(), ^{ [weakSelf recoverGraph:engine]; });
    }];
    [self.lock lock];
    _captureEngine = self.engine;
    [self.lock unlock];
}

- (void)afterRecovery:(dispatch_block_t)command {
    if (!_recovering && !self.engine.isRunning) [self recoverGraph:self.engine];
    // The stdin reader waits for the command to run before submitting another.
    if (_recovering) _deferredCommand = [command copy];
    else command();
}

- (void)recoverGraph:(AVAudioEngine *)engine {
    if (_stopped || _recovering || !engine || engine != self.engine) return;
    _recovering = YES;
    // No old PCM may follow the boundary, and freshly captured PCM may only follow it.
    uint64_t discarded[] = {CFSwapInt64HostToLittle(self.epoch), CFSwapInt64HostToLittle(self.queuedSamples)};
    [self.lock lock];
    _captureEngine = nil;
    [self appendEvent:6 payload:[NSData dataWithBytes:discarded length:sizeof discarded]];
    [self.lock unlock];
    [self removeGraph];
    // Yield to the route notifications and release the old graph before opening a new one.
    dispatch_async(dispatch_get_main_queue(), ^{ [self retryGraph:recoveryAttempts]; });
}

- (void)retryGraph:(NSUInteger)attempts {
    if (_stopped) return;
    self.engine = [AVAudioEngine new];
    self.player = [AVAudioPlayerNode new];
    NSError *error = nil;
    if ([self start:&error]) {
        _recovering = NO;
        dispatch_block_t command = _deferredCommand;
        _deferredCommand = nil;
        if (command) command();
        return;
    }
    [self removeGraph];
    if (attempts == 1) {
        _deferredCommand = nil;
        [self fail:[NSString stringWithFormat:@"Could not recover the microphone and speaker after the audio route changed: %@", error.localizedDescription]];
        return;
    }
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 250 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
        [self retryGraph:attempts - 1];
    });
}

- (void)startWriter {
    dispatch_queue_t queue = dispatch_queue_create("ai.entropy.boubou.audio.pipe", DISPATCH_QUEUE_SERIAL);
    self.writer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, queue);
    dispatch_source_set_timer(self.writer, DISPATCH_TIME_NOW, 10 * NSEC_PER_MSEC, NSEC_PER_MSEC);
    __weak AudioHost *weakSelf = self;
    dispatch_source_set_event_handler(self.writer, ^{
        @autoreleasepool {
            AudioHost *host = weakSelf;
            if (!host) return;
            [host.lock lock];
            NSArray<NSData *> *batch = [host.events copy];
            [host.events removeAllObjects];
            NSString *failure = host.failure;
            [host.lock unlock];
            if (failure) {
                writeData(packet(4, [failure dataUsingEncoding:NSUTF8StringEncoding]));
                [host finishWithStatus:1];
                return;
            }
            for (NSData *data in batch) {
                if (!writeData(data)) { [host finishWithStatus:1]; return; }
            }
        }
    });
    dispatch_resume(self.writer);
}

- (void)finishWithStatus:(int)status {
    dispatch_async(dispatch_get_main_queue(), ^{ [self stop]; exit(status); });
}

// Player time runs while the player is on, also without audio, and restarts at 0 when it stops.
- (AVAudioFramePosition)playerTime {
    AVAudioTime *rendered = self.player.lastRenderTime;
    AVAudioTime *time = rendered ? [self.player playerTimeForNodeTime:rendered] : nil;
    if (!time.isSampleTimeValid || time.sampleRate <= 0) return 0;
    return MAX(0, (AVAudioFramePosition)llround(time.sampleTime * 24000.0 / time.sampleRate));
}

- (BOOL)playback:(NSData *)payload error:(NSError **)error {
    if (payload.length < 8 || (payload.length - 8) % 2 != 0) {
        *error = audioError(@"Malformed playback packet");
        return NO;
    }
    uint64_t incomingEpoch = readU64(payload, 0);
    if (incomingEpoch != self.epoch) return YES;
    NSUInteger count = (payload.length - 8) / 2;
    if (count == 0) return YES;
    if (self.queuedSamples + count > 24000 * 30) {
        *error = audioError(@"Playback exceeded the 30-second queue limit");
        return NO;
    }
    AVAudioPCMBuffer *buffer = [[AVAudioPCMBuffer alloc] initWithPCMFormat:self.playFormat frameCapacity:(AVAudioFrameCount)count];
    if (!buffer || !buffer.floatChannelData) {
        *error = audioError(@"Could not allocate a playback buffer");
        return NO;
    }
    buffer.frameLength = (AVAudioFrameCount)count;
    const uint8_t *bytes = payload.bytes;
    for (NSUInteger index = 0; index < count; index++) {
        uint16_t value;
        memcpy(&value, bytes + 8 + index * 2, 2);
        buffer.floatChannelData[0][index] = (int16_t)CFSwapInt16LittleToHost(value) / 32768.0f;
    }
    AVAudioFramePosition now = [self playerTime];
    if (_replying && now > _scheduledEnd) {
        uint64_t missing[] = {CFSwapInt64HostToLittle(incomingEpoch), CFSwapInt64HostToLittle((uint64_t)(now - _scheduledEnd))};
        [self emit:8 payload:[NSData dataWithBytes:missing length:sizeof missing]];
    }
    _scheduledEnd = MAX(_scheduledEnd, now) + (AVAudioFramePosition)count;
    _replying = YES;
    self.queuedSamples += count;
    atomic_store_explicit(&_playbackQueued, YES, memory_order_relaxed);
    __weak AVAudioEngine *weakEngine = self.engine;
    __weak AudioHost *weakSelf = self;
    [self.player scheduleBuffer:buffer completionCallbackType:AVAudioPlayerNodeCompletionDataPlayedBack completionHandler:^(AVAudioPlayerNodeCompletionCallbackType type) {
        AudioHost *host = weakSelf;
        if (!host) return;
        dispatch_async(dispatch_get_main_queue(), ^{
            // Stopping a player can complete buffers without playing them. A route
            // change can stop the engine before its notification reaches this queue.
            AVAudioEngine *engine = weakEngine;
            if (incomingEpoch != host.epoch || engine != host.engine || !engine.isRunning) return;
            host.queuedSamples -= count;
            uint64_t acknowledgment[] = {CFSwapInt64HostToLittle(incomingEpoch), CFSwapInt64HostToLittle(count)};
            [host emit:3 payload:[NSData dataWithBytes:acknowledgment length:sizeof acknowledgment]];
            atomic_store_explicit(&host->_playbackQueued, host.queuedSamples != 0, memory_order_relaxed);
        });
    }];
    return YES;
}

- (BOOL)clear:(NSData *)payload error:(NSError **)error {
    if (payload.length != 8) { *error = audioError(@"Malformed clear packet"); return NO; }
    self.epoch = readU64(payload, 0);
    // Read it now, because stop resets the player time. Without a valid time, count the whole queue.
    AVAudioFramePosition left = MAX(0, _scheduledEnd - [self playerTime]);
    uint64_t cleared[] = {CFSwapInt64HostToLittle(self.epoch), CFSwapInt64HostToLittle(MIN((uint64_t)left, (uint64_t)self.queuedSamples))};
    // stop discards scheduled audio and the currently rendered buffer.
    [self.player stop];
    _scheduledEnd = 0;
    _replying = NO;
    self.queuedSamples = 0;
    atomic_store_explicit(&_playbackQueued, NO, memory_order_relaxed);
    if (self.engine.isRunning) [self.player play];
    [self emit:5 payload:[NSData dataWithBytes:cleared length:sizeof cleared]];
    return YES;
}

// Buffers that are still scheduled play on. The wait for the next reply is no gap.
- (BOOL)finish:(NSData *)payload error:(NSError **)error {
    if (payload.length != 8) { *error = audioError(@"Malformed finish packet"); return NO; }
    if (readU64(payload, 0) == self.epoch) _replying = NO;
    return YES;
}

- (void)stopVoiceDetection {
    if (_voiceListener) {
        AudioObjectRemovePropertyListenerBlock(_voiceDevice, &voiceStateAddress, _voiceQueue, _voiceListener);
        // A removed device can still have an old callback queued. Invalidate it on
        // the listener queue before any replacement graph can select system VAD.
        dispatch_sync(_voiceQueue, ^{ self->_voiceGeneration++; });
        _voiceListener = nil;
    }
    if (_voiceDetectionChanged) {
        OSStatus status = AudioObjectSetPropertyData(_voiceDevice, &voiceEnableAddress, 0, NULL, sizeof _originalVoiceDetection, &_originalVoiceDetection);
        if (status != noErr) {
            fprintf(stderr, "Boubou could not restore the microphone voice detection setting (CoreAudio %d).\n", (int)status);
        }
        _voiceDetectionChanged = NO;
    }
}

- (void)removeGraph {
    [self.lock lock];
    _captureEngine = nil;
    [self.lock unlock];
    if (self.observer) {
        [[NSNotificationCenter defaultCenter] removeObserver:self.observer];
        self.observer = nil;
    }
    [self stopVoiceDetection];
    _scheduledEnd = 0;
    _replying = NO;
    self.queuedSamples = 0;
    atomic_store_explicit(&_playbackQueued, NO, memory_order_relaxed);
    [self.player stop];
    [self.engine stop];
    if (_tapInstalled) {
        [self.engine.inputNode removeTapOnBus:0];
        _tapInstalled = NO;
    }
    self.player = nil;
    self.engine = nil;
}

- (void)stop {
    if (_stopped) return;
    _stopped = YES;
    _deferredCommand = nil;
    [self removeGraph];
    if (self.writer) dispatch_source_cancel(self.writer);
}
@end

static BOOL microphonePermission(void) {
    AVAuthorizationStatus status = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
    if (status == AVAuthorizationStatusAuthorized) return YES;
    if (status != AVAuthorizationStatusNotDetermined) return NO;
    dispatch_semaphore_t finished = dispatch_semaphore_create(0);
    __block BOOL allowed = NO;
    [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(BOOL granted) {
        allowed = granted;
        dispatch_semaphore_signal(finished);
    }];
    dispatch_semaphore_wait(finished, DISPATCH_TIME_FOREVER);
    return allowed;
}

typedef enum { AudioInvalidArgs, AudioAutomatic, AudioManual, AudioInventory } AudioMode;

static AudioMode audioMode(int argc, const char *argv[]) {
    if (argc == 1) return AudioAutomatic;
    if (argc != 2) return AudioInvalidArgs;
    if (strcmp(argv[1], "--manual") == 0) return AudioManual;
    if (strcmp(argv[1], "--devices") == 0) return AudioInventory;
    return AudioInvalidArgs;
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        signal(SIGPIPE, SIG_IGN);
        AudioMode mode = audioMode(argc, argv);
        if (mode == AudioInvalidArgs) return 2;
        if (mode == AudioInventory) return writeInventory();
        if (!microphonePermission()) {
            NSString *message = @"Microphone access was denied. Enable Boubou or your terminal in System Settings > Privacy & Security > Microphone, then retry.";
            writeData(packet(4, [message dataUsingEncoding:NSUTF8StringEncoding]));
            return 1;
        }
        AudioHost *host = [AudioHost new];
        host.manualRecording = mode == AudioManual;
        NSError *startupError = nil;
        if (![host start:&startupError]) {
            [host stop];
            writeData(packet(4, [startupError.localizedDescription dataUsingEncoding:NSUTF8StringEncoding]));
            return 1;
        }
        if (!writeData(packet(1, nil))) { [host stop]; return 1; }
        [host startWriter];
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
            @autoreleasepool {
                while (YES) {
                    BOOL eof = NO;
                    NSString *failure = nil;
                    NSData *header = readExactly(5, &eof, &failure);
                    if (!header) {
                        if (failure) { [host fail:failure]; return; }
                        break;
                    }
                    uint32_t length;
                    memcpy(&length, (const uint8_t *)header.bytes + 1, 4);
                    length = CFSwapInt32LittleToHost(length);
                    if (length > 2000000) { [host fail:@"Audio command is too large"]; return; }
                    NSData *payload = readExactly(length, &eof, &failure);
                    if (!payload) { [host fail:failure ?: @"Audio command has no payload"]; return; }
                    uint8_t kind = ((const uint8_t *)header.bytes)[0];
                    if (kind == 3) break;
                    dispatch_semaphore_t applied = dispatch_semaphore_create(0);
                    __block NSError *commandError = nil;
                    dispatch_async(dispatch_get_main_queue(), ^{
                        [host afterRecovery:^{
                            if (kind == 1) [host playback:payload error:&commandError];
                            else if (kind == 2) [host clear:payload error:&commandError];
                            else if (kind == 4) [host finish:payload error:&commandError];
                            else commandError = audioError(@"Unknown audio command");
                            dispatch_semaphore_signal(applied);
                        }];
                    });
                    dispatch_semaphore_wait(applied, DISPATCH_TIME_FOREVER);
                    if (commandError) { [host fail:commandError.localizedDescription]; return; }
                }
                dispatch_async(dispatch_get_main_queue(), ^{ [host stop]; exit(0); });
            }
        });
        [[NSRunLoop mainRunLoop] run];
    }
    return 0;
}
