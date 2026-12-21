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
#endif
