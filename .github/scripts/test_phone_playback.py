"""Runs the phone page's own playback code with a stand-in for the browser's audio."""

import json
from pathlib import Path
import re
import shutil
import subprocess
import unittest

PAGE = Path(__file__).parents[2] / "src/serve.html"
# The stand-in's times are in samples of the page's 24 kHz clock.
BROWSER = r"""
const RATE = 24000, log = { starts: [], stops: [], gaps: [], ramps: [] };
let nodes = 0;
const sample = (at) => Math.round(at * RATE);
const document = { body: { dataset: {}, style: { setProperty() {} } } };
const character = { speak() {}, hush() {} }, WebSocket = { OPEN: 1 }, timers = [];
const setTimeout = (run, ms) => timers.push([run, ms]), show = () => {};
let session;
const speaker = {
  currentTime: 0,
  destination: 'speaker',
  createBuffer: (_, length) => ({ duration: length / RATE, getChannelData: () => new Float32Array(length) }),
  createBufferSource() {
    const source = { connect: (to) => { source.to = to.name; }, stop: (at) => log.stops.push(sample(at)) };
    source.start = (at) => log.starts.push([sample(at), source.to]);
    return source;
  },
  createGain() {
    const name = ++nodes, ramp = (to, at) => log.ramps.push([name, to, sample(at)]);
    return { name, connect() {}, gain: { setValueAtTime: ramp, linearRampToValueAtTime: ramp } };
  },
};
const socket = { readyState: 1, send: (text) => log.gaps.push(JSON.parse(text).gap) };
const talk = { speaker, socket, epoch: 0, next: 0, replying: false, playing: new Set() };
// Plays 100 ms that arrive at this many milliseconds.
function arrive(ms) {
  speaker.currentTime = ms / 1000;
  play(talk, new Int16Array(2400).buffer);
}
"""


@unittest.skipUnless(shutil.which("node"), "requires Node")
class PhonePlayback(unittest.TestCase):
    def run_page(self, steps):
        page = PAGE.read_text("utf-8")
        code = [re.search(rf"^  function {name}\(.*?^  }}$", page, re.S | re.M).group() for name in ("level", "end", "play", "clear")]
        script = "\n".join([BROWSER, *code, steps, "console.log(JSON.stringify(log));"])
        done = subprocess.run(["node", "-"], input=script, capture_output=True, text=True, timeout=30)
        self.assertEqual(done.returncode, 0, done.stderr)
        return json.loads(done.stdout)

    def test_only_a_page_with_nothing_left_to_play_adds_its_lead(self):
        # The second piece comes 10 ms before the first has played, and the third 40 ms late.
        log = self.run_page("""
            arrive(0); arrive(140); arrive(290);
            talk.replying = false; arrive(430); arrive(900);
            for (const source of [...talk.playing]) source.onended();
        """)
        starts = [50, 150, 340, 440, 950]
        self.assertEqual([at for at, _ in log["starts"]], [ms * 24 for ms in starts])
        self.assertEqual(log["gaps"], [ms * 24 for ms in (0, 0, 90, 0, 410)])

    def test_a_stop_fades_what_plays_and_not_the_next_reply(self):
        log = self.run_page("""
            arrive(0); talk.replying = false; arrive(10);
            speaker.currentTime = .1;
            clear(talk, 1); arrive(101); clear(talk, 2); clear(talk, 3);
        """)
        self.assertEqual([to for _, to in log["starts"]], [1, 1, 2])
        self.assertEqual(log["starts"][2][0], 151 * 24)
        self.assertEqual(log["stops"], [110 * 24, 110 * 24, 111 * 24])
        self.assertEqual(log["ramps"], [[1, 1, 2400], [1, 0, 2640], [2, 1, 2424], [2, 0, 2664]])

    def test_the_stop_button_fades_the_reply_before_it_closes_the_speaker(self):
        log = self.run_page("""
            log.closed = [];
            speaker.close = () => log.closed.push(speaker.state = 'closed');
            session = talk; talk.socket = null;
            talk.playing.add({ stop: (at) => log.stops.push(sample(at)) });
            talk.gain = speaker.createGain();
            end(talk); end(talk);
            log.early = log.closed.length;
            for (const [run, ms] of timers) if (ms >= 100) run();
        """)
        self.assertEqual((log["ramps"], log["stops"]), ([[1, 1, 0], [1, 0, 240]], [240]))
        self.assertEqual((log["early"], log["closed"]), (0, ["closed"]))


if __name__ == "__main__":
    unittest.main()
