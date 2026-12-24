#include "audio_route_probe_checks.h"
#include <assert.h>

enum { FRAMES = 4800 };

// One channel of a 100 ms buffer that holds sines of these amplitudes and other sound of this power.
static struct probe_tones sound(double at440, double at880, double other) {
    return (struct probe_tones){
        .energy = FRAMES * (at440 * at440 / 2 + at880 * at880 / 2 + other),
        .cos440 = FRAMES * at440 / 2, .sin880 = FRAMES * at880 / 2,
    };
}

static void hear(struct probe_run *run, unsigned buffers, unsigned channels, unsigned loud, struct probe_tones tones) {
    struct probe_buffer buffer = {.channels = channels, .frames = FRAMES, .seconds = 0.1};
    buffer.tones[loud] = tones;
    while (buffers--) probe_hear(run, &buffer);
}

static const struct probe_use selected = {.readable = true, .selected = true};
static const struct probe_use other = {.readable = true, .other = true};
static const struct probe_use idle = {.readable = true};
static const struct probe_use unreadable;

static struct probe_sample steady(void) {
    return (struct probe_sample){
        .census_read = true, .census_same = true, .input_present = true, .output_present = true,
        .input = selected, .output = selected,
    };
}

// One second as selected, with the marker on the last of nine channels.
static struct probe_run started(void) {
    struct probe_run run = {0};
    for (int i = 0; i < 10; i++) {
        hear(&run, 1, 9, 8, sound(0.05, 0, 0));
        probe_observe(&run, steady());
        probe_read_back(&run, selected, selected);
    }
    return run;
}

static enum probe_verdict after(struct probe_sample sample) {
    struct probe_run run = started();
    probe_observe(&run, sample);
    // A later good sample must not hide what was seen.
    probe_observe(&run, steady());
    return probe_verdict(&run);
}

static enum probe_verdict after_read_back(struct probe_use input, struct probe_use output) {
    struct probe_run run = started();
    probe_read_back(&run, input, output);
    probe_read_back(&run, selected, selected);
    return probe_verdict(&run);
}

static void check_markers(void) {
    struct probe_run run = started();
    assert(run.channels == 9 && run.buffers == 10);
    assert(!strcmp(probe_channel_name(&run.channel[0]), "silent"));
    assert(!strcmp(probe_channel_name(&run.channel[8]), "440"));

    run = (struct probe_run){0};
    assert(!strcmp(probe_channel_name(&run.channel[0]), "insufficient"));
    hear(&run, 4, 1, 0, sound(0.05, 0, 0));
    assert(!strcmp(probe_channel_name(&run.channel[0]), "insufficient"));
    hear(&run, 2, 1, 0, sound(0, 0.001, 0));
    assert(!strcmp(probe_channel_name(&run.channel[0]), "no-marker"));
    hear(&run, 4, 1, 0, sound(0, 0.001, 0));
    assert(!strcmp(probe_channel_name(&run.channel[0]), "880"));
    hear(&run, 6, 1, 0, sound(0.05, 0.05, 0));
    assert(!strcmp(probe_channel_name(&run.channel[0]), "440+880"));

    // Brief tones with gaps, and a tone well below the rest of the sound.
    run = (struct probe_run){0};
    for (int i = 0; i < 5; i++) {
        hear(&run, 3, 1, 0, sound(0.05, 0, 0));
        hear(&run, 1, 1, 0, sound(0, 0, 0.001));
    }
    hear(&run, 10, 1, 0, sound(0.01, 0, 0.001));
    assert(!strcmp(probe_channel_name(&run.channel[0]), "no-marker"));

    // Below the floor is silence, even when it is a pure tone.
    run = (struct probe_run){0};
    hear(&run, 10, 1, 0, sound(0.00005, 0, 0));
    assert(!strcmp(probe_channel_name(&run.channel[0]), "silent"));

    // Buffers that cannot be judged are not silence.
    run = (struct probe_run){0};
    struct probe_tones broken = sound(0.05, 0, 0);
    broken.energy = 0.0 / 0.0;
    hear(&run, 10, 1, 0, broken);
    struct probe_buffer brief = {.channels = 1, .frames = 240, .seconds = 0.005, .tones = {sound(0.05, 0, 0)}};
    for (int i = 0; i < 1000; i++) probe_hear(&run, &brief);
    assert(!strcmp(probe_channel_name(&run.channel[0]), "insufficient"));
}

static void check_devices(void) {
    struct probe_use use = idle;
    probe_use_add(&use, 30, 10, 0, false);
    assert(!use.selected && !use.other);
    probe_use_add(&use, 10, 10, 0, true);
    assert(use.selected && !use.other);
    probe_use_add(&use, 20, 10, 0, true);
    assert(use.selected && use.other);

    // The selected speaker, 20, among the session's inputs. It counts if it has a microphone or may have one.
    for (int channels = -1; channels <= 1; channels++) {
        use = selected;
        probe_use_add(&use, 20, 10, probe_output_only(20, channels), true);
        assert(use.selected && use.other == (channels != 0));
    }
    // Any other device still counts.
    use = selected;
    probe_use_add(&use, 30, 10, probe_output_only(20, 0), true);
    assert(use.other);
}

static void check_verdicts(void) {
    struct probe_run run = started();
    assert(probe_verdict(&run) == PROBE_CLEAN);
    run = (struct probe_run){0};
    assert(probe_verdict(&run) == PROBE_INCONCLUSIVE);

    // Device changes after startup.
    struct probe_sample sample = steady();
    sample.input_present = sample.census_same = false;
    assert(after(sample) == PROBE_ROUTE_LOST);
    sample.input = other;
    assert(after(sample) == PROBE_UNEXPECTED_SWITCH);
    sample = steady();
    sample.output_present = sample.census_same = false;
    assert(after(sample) == PROBE_ROUTE_LOST);
    sample = steady();
    sample.output.other = true;
    assert(after(sample) == PROBE_UNEXPECTED_SWITCH);
    assert(after_read_back(other, selected) == PROBE_UNEXPECTED_SWITCH);
    assert(after_read_back(selected, other) == PROBE_UNEXPECTED_SWITCH);

    // Observations that prove neither a loss nor a clean run.
    sample = steady();
    sample.census_same = false;
    assert(after(sample) == PROBE_INCONCLUSIVE);
    sample = (struct probe_sample){.input = selected, .output = selected};
    assert(after(sample) == PROBE_INCONCLUSIVE);
    sample = steady();
    sample.input = unreadable;
    assert(after(sample) == PROBE_INCONCLUSIVE);
    sample = steady();
    sample.output = unreadable;
    assert(after(sample) == PROBE_INCONCLUSIVE);
    assert(after_read_back(unreadable, selected) == PROBE_INCONCLUSIVE);
    assert(after_read_back(selected, unreadable) == PROBE_INCONCLUSIVE);

    // The session was never seen on one of the selected devices.
    for (int direction = 0; direction < 2; direction++) {
        run = (struct probe_run){0};
        hear(&run, 10, 1, 0, sound(0.05, 0, 0));
        sample = steady();
        if (direction) sample.output = idle; else sample.input = idle;
        probe_observe(&run, sample);
        assert(probe_verdict(&run) == PROBE_INCONCLUSIVE);
    }

    // The session leaves a selected device that stays listed. A shorter gap is tolerated.
    for (int direction = 0; direction < 2; direction++) {
        run = started();
        sample = steady();
        if (direction) sample.output = idle; else sample.input = idle;
        for (int i = 0; i < 2 * PROBE_GAP_SAMPLES - 1; i++) {
            hear(&run, 1, 9, 8, sound(0.05, 0, 0));
            probe_observe(&run, i == PROBE_GAP_SAMPLES - 1 ? steady() : sample);
        }
        assert(probe_verdict(&run) == PROBE_CLEAN);
        for (int i = 0; i < PROBE_GAP_SAMPLES; i++) {
            hear(&run, 1, 9, 8, sound(0.05, 0, 0));
            probe_observe(&run, i ? sample : steady());
        }
        assert(probe_verdict(&run) == PROBE_CLEAN);
        hear(&run, 1, 9, 8, sound(0.05, 0, 0));
        probe_observe(&run, sample);
        probe_observe(&run, steady());
        assert(probe_verdict(&run) == PROBE_INCONCLUSIVE);
    }

    // The marker stops although buffers keep coming, as silence or as values that cannot be judged.
    for (int broken = 0; broken < 2; broken++) {
        struct probe_tones lost = sound(0, 0, 0);
        if (broken) lost.energy = 0.0 / 0.0;
        run = started();
        hear(&run, 4, 9, 8, lost);
        hear(&run, 5, 9, 2, sound(0.05, 0, 0));
        assert(probe_verdict(&run) == PROBE_CLEAN);
        hear(&run, 11, 9, 8, lost);
        hear(&run, 10, 9, 8, sound(0.05, 0, 0));
        assert(probe_verdict(&run) == PROBE_INCONCLUSIVE);
    }

    // No marker, and the marker of the other microphone.
    run = (struct probe_run){0};
    hear(&run, 10, 9, 0, sound(0, 0, 0));
    probe_observe(&run, steady());
    assert(probe_verdict(&run) == PROBE_INCONCLUSIVE);
    run = started();
    hear(&run, 5, 9, 3, sound(0, 0.05, 0));
    assert(probe_verdict(&run) == PROBE_INCONCLUSIVE);

    // Buffers stop although both devices stay.
    run = started();
    for (int i = 0; i < PROBE_GAP_SAMPLES - 1; i++) probe_observe(&run, steady());
    assert(probe_verdict(&run) == PROBE_CLEAN);
    probe_observe(&run, steady());
    assert(probe_verdict(&run) == PROBE_INCONCLUSIVE);
    hear(&run, 1, 9, 8, sound(0.05, 0, 0));
    probe_observe(&run, steady());
    assert(probe_verdict(&run) == PROBE_INCONCLUSIVE);
}

static void check_stop(void) {
    assert(probe_lost(0, false, false) && probe_lost(0, true, true));
    assert(probe_lost(1, true, false) && probe_lost(-1, true, false));
    assert(!probe_lost(1, true, true) && !probe_lost(1, false, false) && !probe_lost(-1, false, false));

    // Only the first loss stops the session, and a signal without a loss does not use that up.
    struct probe_stop stop = {0};
    assert(!probe_stop_begin(&stop, PROBE_DEVICE_LIST, false, false, 90));
    assert(!stop.signal);
    assert(probe_stop_begin(&stop, PROBE_DEVICE_ALIVE, true, false, 100));
    assert(!probe_stop_begin(&stop, PROBE_DEVICE_LIST, true, true, 110));
    assert(stop.signal == PROBE_DEVICE_ALIVE && stop.input_lost && !stop.output_lost);
    assert(stop.signal_ticks == 100 && !stop.stopped_ticks);
    struct probe_stop begun = stop;
    probe_stop_end(&stop, true, 0, 0, 120);
    for (int unit = -1; unit <= 1; unit += 2) {
        probe_stop_end(&stop, false, unit, 0, 120);
        probe_stop_end(&stop, false, 0, unit, 120);
    }
    assert(!stop.stopped_ticks);
    probe_stop_end(&stop, false, 0, 0, 130);
    assert(stop.stopped_ticks == 130 && stop.signal_ticks == 100);

    // Nothing was lost.
    struct probe_run run = started();
    run.stop_on_loss = true;
    assert(probe_verdict(&run) == PROBE_CLEAN);

    // The session stops and leaves its devices, although the poll never missed them.
    struct probe_sample sample = steady();
    sample.input = sample.output = idle;
    for (int direction = 0; direction < 2; direction++) {
        run = started();
        run.stop_on_loss = true;
        struct probe_stop lost = stop;
        lost.input_lost = !direction;
        lost.output_lost = direction;
        probe_note_stop(&run, lost);
        assert(run.input_lost == !direction && run.output_lost == direction);
        for (int i = 0; i < 2 * PROBE_GAP_SAMPLES; i++) probe_observe(&run, sample);
        assert(probe_verdict(&run) == PROBE_ROUTE_LOST);
        // A later switch still counts.
        sample.input = other;
        probe_observe(&run, sample);
        sample.input = idle;
        probe_observe(&run, sample);
        assert(probe_verdict(&run) == PROBE_UNEXPECTED_SWITCH);
    }

    // The loss came, but no stop, or one that did not end. A switch still counts.
    sample = steady();
    sample.input_present = sample.census_same = false;
    for (int signalled = 0; signalled < 2; signalled++) {
        run = started();
        run.stop_on_loss = true;
        if (signalled) probe_note_stop(&run, begun);
        probe_observe(&run, sample);
        assert(probe_verdict(&run) == PROBE_INCONCLUSIVE);
        probe_read_back(&run, other, selected);
        assert(probe_verdict(&run) == PROBE_UNEXPECTED_SWITCH);
    }

    assert(!strcmp(probe_signal_name(PROBE_NO_SIGNAL), "none"));
    assert(!strcmp(probe_signal_name(PROBE_DEVICE_ALIVE), "device-alive"));
    assert(!strcmp(probe_signal_name(PROBE_DEVICE_LIST), "device-list"));
    assert(!strcmp(probe_signal_name(PROBE_POLL), "poll"));
}

static void check_names(void) {
    // Tests of a run rely on these numbers. 1 and 2 belong to setup failures and bad arguments.
    assert(PROBE_CLEAN == 0 && PROBE_ROUTE_LOST == 3 && PROBE_UNEXPECTED_SWITCH == 4 && PROBE_INCONCLUSIVE == 5);
    assert(!strcmp(probe_verdict_name(PROBE_CLEAN), "clean"));
    assert(!strcmp(probe_verdict_name(PROBE_ROUTE_LOST), "route-lost"));
    assert(!strcmp(probe_verdict_name(PROBE_UNEXPECTED_SWITCH), "unexpected-switch"));
    assert(!strcmp(probe_verdict_name(PROBE_INCONCLUSIVE), "inconclusive"));
}

int main(void) {
    assert(probe_confirmed("YES\n"));
    assert(!probe_confirmed(NULL));
    assert(!probe_confirmed("yes\n"));
    assert(!probe_confirmed("YES extra\n"));
    assert(probe_pins_match(0, 4, 10, 0, 4, 20, 10, 20, true));
    assert(!probe_pins_match(-1, 4, 10, 0, 4, 20, 10, 20, true));
    assert(!probe_pins_match(0, 4, 10, -1, 4, 20, 10, 20, true));
    assert(!probe_pins_match(0, 2, 10, 0, 4, 20, 10, 20, true));
    assert(!probe_pins_match(0, 4, 10, 0, 2, 20, 10, 20, true));
    assert(!probe_pins_match(0, 4, 11, 0, 4, 20, 10, 20, true));
    assert(!probe_pins_match(0, 4, 10, 0, 4, 21, 10, 20, true));
    assert(!probe_pins_match(0, 4, 10, 0, 4, 20, 10, 20, false));
    check_markers();
    check_devices();
    check_verdicts();
    check_stop();
    check_names();
    return 0;
}
