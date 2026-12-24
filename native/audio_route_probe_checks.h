#ifndef BOUBOU_AUDIO_ROUTE_PROBE_CHECKS_H
#define BOUBOU_AUDIO_ROUTE_PROBE_CHECKS_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

static inline bool probe_confirmed(const char *answer) {
    return answer && strcmp(answer, "YES\n") == 0;
}

static inline bool probe_pins_match(int input_status, size_t input_size, uint32_t actual_input,
                                    int output_status, size_t output_size, uint32_t actual_output,
                                    uint32_t input, uint32_t output, bool same_census) {
    return input_status == 0 && output_status == 0 && input_size == sizeof(uint32_t) &&
        output_size == sizeof(uint32_t) && actual_input == input && actual_output == output && same_census;
}

// One second without buffers, the marker or a selected device is too long a gap for a clean run.
enum { PROBE_CHANNELS = 64, PROBE_SAMPLE_MS = 100, PROBE_GAP_SAMPLES = 10 };

// Sums over one channel of one buffer: squared samples, and samples times each tone.
struct probe_tones { double energy, cos440, sin440, cos880, sin880; };
struct probe_buffer {
    unsigned channels, frames;
    double seconds;
    struct probe_tones tones[PROBE_CHANNELS];
};
struct probe_channel {
    double usable, streak440, streak880; // seconds
    double power440, power880;           // sums over buffers; a sine of amplitude A adds A * A / 4
    bool signal, heard440, heard880;
};

// Whether the devices named by one source include the selected one, or another listed one.
struct probe_use { bool readable, selected, other; };
struct probe_sample {
    bool census_read, census_same, input_present, output_present;
    struct probe_use input, output;
};

// What told --stop-on-loss first: a listener on a selected device or on the device list, or a direct read.
enum probe_signal { PROBE_NO_SIGNAL, PROBE_DEVICE_ALIVE, PROBE_DEVICE_LIST, PROBE_POLL };
struct probe_stop {
    enum probe_signal signal;
    bool input_lost, output_lost;
    uint64_t signal_ticks, stopped_ticks; // host time; 0 is never
};

// Everything one run observed. Flags stay set once seen.
struct probe_run {
    bool input_lost, output_lost, census_changed, unreadable;
    bool session_input_seen, session_output_seen, session_input_other, session_output_other;
    bool readback_input_other, readback_output_other;
    bool session_input_left, session_output_left;
    bool input_stalled, marker_heard, marker_lost;
    unsigned quiet_samples, input_gap, output_gap, channels;
    double marker_gap; // seconds
    uint64_t buffers, sampled_buffers;
    struct probe_channel channel[PROBE_CHANNELS];
    bool stop_on_loss;
    struct probe_stop stop;
};

// These are exit codes. 1 means the probe stopped before a verdict and 2 means bad arguments.
enum probe_verdict { PROBE_CLEAN = 0, PROBE_ROUTE_LOST = 3, PROBE_UNEXPECTED_SWITCH = 4, PROBE_INCONCLUSIVE = 5 };

// A marker is a tone that holds a quarter of the channel's power for half a second without a break.
static inline bool probe_heard(double *streak, double power, double mean, double seconds) {
    *streak = power >= 2.5e-9 && 2 * power >= 0.25 * mean ? *streak + seconds : 0;
    return *streak >= 0.5;
}

static inline void probe_hear(struct probe_run *run, const struct probe_buffer *buffer) {
    run->buffers++;
    if (run->channels < buffer->channels) run->channels = buffer->channels;
    bool marked = false;
    for (unsigned i = 0; i < buffer->channels; i++) {
        const struct probe_tones *tones = &buffer->tones[i];
        struct probe_channel *channel = &run->channel[i];
        // Too short to tell the tones apart, or not finite.
        if (buffer->seconds < 0.01 || !(tones->energy <= 1e300)) {
            channel->streak440 = channel->streak880 = 0;
            continue;
        }
        double frames = buffer->frames, mean = tones->energy / frames;
        double power440 = (tones->cos440 * tones->cos440 + tones->sin440 * tones->sin440) / (frames * frames);
        double power880 = (tones->cos880 * tones->cos880 + tones->sin880 * tones->sin880) / (frames * frames);
        channel->usable += buffer->seconds;
        channel->power440 += power440;
        channel->power880 += power880;
        if (mean >= 5e-9) channel->signal = true;
        if (probe_heard(&channel->streak440, power440, mean, buffer->seconds)) channel->heard440 = marked = true;
        if (probe_heard(&channel->streak880, power880, mean, buffer->seconds)) channel->heard880 = true;
    }
    if (marked) run->marker_heard = true;
    run->marker_gap = marked ? 0 : run->marker_gap + buffer->seconds;
    if (run->marker_heard && run->marker_gap * 1000 >= PROBE_GAP_SAMPLES * PROBE_SAMPLE_MS) run->marker_lost = true;
}

static inline const char *probe_channel_name(const struct probe_channel *channel) {
    if (channel->heard440) return channel->heard880 ? "440+880" : "440";
    if (channel->heard880) return "880";
    if (channel->usable < 0.5) return "insufficient";
    return channel->signal ? "no-marker" : "silent";
}

// Voice processing also lists the selected output among the session's inputs. It is not another microphone
// if it is known to have no input channels. -1 channels is unreadable, and device 0 is none.
static inline uint32_t probe_output_only(uint32_t output, int input_channels) {
    return input_channels == 0 ? output : 0;
}

// A device outside the census is a private aggregate or already gone, so it proves neither route.
static inline void probe_use_add(struct probe_use *use, uint32_t device, uint32_t selected, uint32_t output_only, bool in_census) {
    if (device == selected) use->selected = true;
    else if (in_census && device != output_only) use->other = true;
}

// Whether a device that the session used has been missing from its devices for too long.
static inline bool probe_left(unsigned *gap, bool seen, struct probe_use use) {
    *gap = seen && !use.selected ? *gap + 1 : 0;
    return *gap >= PROBE_GAP_SAMPLES;
}

// Call every PROBE_SAMPLE_MS while the session runs.
static inline void probe_observe(struct probe_run *run, struct probe_sample sample) {
    if (!sample.census_read || !sample.input.readable || !sample.output.readable) run->unreadable = true;
    if (sample.census_read) {
        if (!sample.input_present) run->input_lost = true;
        if (!sample.output_present) run->output_lost = true;
        if (!sample.census_same) run->census_changed = true;
    }
    if (sample.input.selected) run->session_input_seen = true;
    if (sample.output.selected) run->session_output_seen = true;
    if (probe_left(&run->input_gap, run->session_input_seen, sample.input)) run->session_input_left = true;
    if (probe_left(&run->output_gap, run->session_output_seen, sample.output)) run->session_output_left = true;
    if (sample.input.other) run->session_input_other = true;
    if (sample.output.other) run->session_output_other = true;
    run->quiet_samples = run->buffers && run->buffers == run->sampled_buffers ? run->quiet_samples + 1 : 0;
    run->sampled_buffers = run->buffers;
    if (run->quiet_samples >= PROBE_GAP_SAMPLES) run->input_stalled = true;
}

static inline void probe_read_back(struct probe_run *run, struct probe_use input, struct probe_use output) {
    if (input.other) run->readback_input_other = true;
    if (output.other) run->readback_output_other = true;
    if ((!input.selected && !input.other) || (!output.selected && !output.other)) run->unreadable = true;
}

// alive is -1 if unreadable. That proves no loss, and neither does a device list that could not be read.
static inline bool probe_lost(int alive, bool census_read, bool present) {
    return alive == 0 || (census_read && !present);
}

// Whether to stop the session now. Only the first loss says so.
static inline bool probe_stop_begin(struct probe_stop *stop, enum probe_signal signal,
                                    bool input_lost, bool output_lost, uint64_t ticks) {
    if (stop->signal || (!input_lost && !output_lost)) return false;
    *stop = (struct probe_stop){.signal = signal, .input_lost = input_lost, .output_lost = output_lost, .signal_ticks = ticks};
    return true;
}

// A stop that left the engine or a unit running is not complete. A unit is -1 if unreadable, which proves no stop.
static inline void probe_stop_end(struct probe_stop *stop, bool engine, int input_unit, int output_unit, uint64_t ticks) {
    if (!engine && input_unit == 0 && output_unit == 0) stop->stopped_ticks = ticks;
}

// The poll can miss a device that came back quickly, so the signal counts as a loss too.
static inline void probe_note_stop(struct probe_run *run, struct probe_stop stop) {
    run->stop = stop;
    if (stop.input_lost) run->input_lost = true;
    if (stop.output_lost) run->output_lost = true;
}

static inline const char *probe_signal_name(enum probe_signal signal) {
    switch (signal) {
        case PROBE_DEVICE_ALIVE: return "device-alive";
        case PROBE_DEVICE_LIST: return "device-list";
        case PROBE_POLL: return "poll";
        case PROBE_NO_SIGNAL: break;
    }
    return "none";
}

// A switch outranks the loss that caused it. Only device observations can report either one:
// what the tap heard can make a run inconclusive, never prove a route.
// A loss without the stop that --stop-on-loss asked for does not test that stop.
static inline enum probe_verdict probe_verdict(const struct probe_run *run) {
    if (run->session_input_other || run->session_output_other ||
        run->readback_input_other || run->readback_output_other) return PROBE_UNEXPECTED_SWITCH;
    if (run->input_lost || run->output_lost)
        return run->stop_on_loss && !run->stop.stopped_ticks ? PROBE_INCONCLUSIVE : PROBE_ROUTE_LOST;
    bool heard880 = false;
    for (unsigned i = 0; i < run->channels; i++) heard880 |= run->channel[i].heard880;
    if (run->census_changed || run->unreadable || run->input_stalled ||
        !run->session_input_seen || !run->session_output_seen || run->session_input_left || run->session_output_left ||
        !run->marker_heard || run->marker_lost || heard880) return PROBE_INCONCLUSIVE;
    return PROBE_CLEAN;
}

static inline const char *probe_verdict_name(enum probe_verdict verdict) {
    switch (verdict) {
        case PROBE_CLEAN: return "clean";
        case PROBE_ROUTE_LOST: return "route-lost";
        case PROBE_UNEXPECTED_SWITCH: return "unexpected-switch";
        case PROBE_INCONCLUSIVE: break;
    }
    return "inconclusive";
}
#endif
