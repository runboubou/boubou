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

// A switch outranks the loss that caused it. Only device observations can report either one:
// what the tap heard can make a run inconclusive, never prove a route.
static inline enum probe_verdict probe_verdict(const struct probe_run *run) {
    if (run->session_input_other || run->session_output_other ||
        run->readback_input_other || run->readback_output_other) return PROBE_UNEXPECTED_SWITCH;
    if (run->input_lost || run->output_lost) return PROBE_ROUTE_LOST;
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
