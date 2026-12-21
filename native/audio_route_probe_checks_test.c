#include "audio_route_probe_checks.h"
#include <assert.h>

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
    return 0;
}
