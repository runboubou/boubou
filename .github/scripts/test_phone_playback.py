"""Runs the phone page's own playback code with a stand-in for the browser's audio."""

import json
from pathlib import Path
import re
import shutil
import subprocess
import unittest

PAGE = Path(__file__).parents[2] / "server/phone.html"
# The stand-in's times are in samples of the page's 24 kHz clock.
BROWSER = r"""
const RATE = 24000, log = { starts: [], stops: [], sent: [], ramps: [], shown: [] };
let nodes = 0;
const sample = (at) => Math.round(at * RATE);
const document = { body: { dataset: {}, style: { setProperty() {} } } };
const status = { textContent: '' };
const listening = 'Listening. Pause and Boubou answers; speak and it stops.';
const character = { speak() {}, hush() {} }, WebSocket = { OPEN: 1 }, timers = [];
const setTimeout = (run, ms) => timers.push([run, ms]);
const show = (state, label, note) => {
  document.body.dataset.state = state;
  status.textContent = note;
  log.shown.push([state, label, note]);
};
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
const socket = {
  readyState: 1,
  send: (text) => log.sent.push(JSON.parse(text)),
  close() { this.readyState = 3; },
};
const talk = {
  speaker, socket, next: 0, ready: false, response: null, cancelled: null,
  playing: new Set(), items: new Map(), pendingTruncates: new Map(),
};
function deliver(event) {
  receive(talk, JSON.stringify(event));
}
// Plays 100 ms of 24 kHz PCM16 that arrive at this many milliseconds as a Realtime delta.
function arrive(ms, itemId = 'item_1', responseId = null) {
  speaker.currentTime = ms / 1000;
  deliver({
    type: 'response.output_audio.delta',
    item_id: itemId,
    content_index: 0,
    response_id: responseId,
    delta: encodePcm(new Int16Array(2400)),
  });
}
"""


@unittest.skipUnless(shutil.which("node"), "requires Node")
class PhonePlayback(unittest.TestCase):
    def run_page(self, steps):
        page = PAGE.read_text("utf-8")
        names = ("level", "encodePcm", "decodePcm", "send", "end", "receive", "play", "clear")
        code = [re.search(rf"^  function {name}\(.*?^  }}$", page, re.S | re.M).group() for name in names]
        script = "\n".join([BROWSER, *code, steps, "console.log(JSON.stringify(log));"])
        done = subprocess.run(["node", "-"], input=script, capture_output=True, text=True, timeout=30)
        self.assertEqual(done.returncode, 0, done.stderr)
        return json.loads(done.stdout)

    def test_only_a_page_with_nothing_left_to_play_adds_its_lead(self):
        # The second piece comes 10 ms before the first has played, and the third 40 ms late.
        log = self.run_page("""
            arrive(0); arrive(140); arrive(290);
            deliver({ type: 'response.done', response: { status: 'completed' } });
            arrive(430, 'item_2'); arrive(900, 'item_2');
            for (const source of [...talk.playing]) source.onended();
        """)
        starts = [50, 150, 340, 440, 950]
        self.assertEqual([at for at, _ in log["starts"]], [ms * 24 for ms in starts])
        self.assertEqual(log["sent"], [])

    def test_a_stop_fades_what_plays_and_not_the_next_reply(self):
        log = self.run_page("""
            arrive(0, 'item_1'); deliver({ type: 'response.done', response: { status: 'completed' } });
            arrive(10, 'item_2');
            speaker.currentTime = .1;
            deliver({ type: 'input_audio_buffer.speech_started' });
            arrive(101, 'item_3');
            deliver({ type: 'input_audio_buffer.speech_started' });
            deliver({ type: 'input_audio_buffer.speech_started' });
        """)
        self.assertEqual([to for _, to in log["starts"]], [1, 1, 2])
        self.assertEqual(log["starts"][2][0], 151 * 24)
        self.assertEqual(log["stops"], [110 * 24, 110 * 24, 111 * 24])
        self.assertEqual(log["ramps"], [[1, 1, 2400], [1, 0, 2640], [2, 1, 2424], [2, 0, 2664]])
        self.assertEqual(log["sent"], [
            {"type": "conversation.item.truncate", "item_id": "item_1", "content_index": 0, "audio_end_ms": 50},
            {"type": "conversation.item.truncate", "item_id": "item_2", "content_index": 0, "audio_end_ms": 0},
            {"type": "conversation.item.truncate", "item_id": "item_3", "content_index": 0, "audio_end_ms": 0},
        ])

    def test_the_stop_button_fades_the_reply_before_it_closes_the_speaker(self):
        log = self.run_page("""
            log.closed = [];
            speaker.close = () => log.closed.push(speaker.state = 'closed');
            session = talk; talk.response = 'resp_1';
            talk.playing.add({ stop: (at) => log.stops.push(sample(at)) });
            talk.gain = speaker.createGain();
            end(talk); end(talk);
            log.early = log.closed.length;
            for (const [run, ms] of timers) if (ms >= 100) run();
        """)
        self.assertEqual((log["ramps"], log["stops"]), ([[1, 1, 0], [1, 0, 240]], [240]))
        self.assertEqual(log["sent"], [{"type": "response.cancel", "event_id": "boubou-stopped"}])
        self.assertEqual((log["early"], log["closed"]), (0, ["closed"]))

    def test_realtime_setup_deferred_truncate_and_error_handling(self):
        log = self.run_page("""
            session = talk;
            deliver({ type: 'session.created', session: { audio: { input: { format: { rate: null } }, output: { format: { rate: null } } } } });
            log.readyBefore = talk.ready;
            deliver({ type: 'session.updated', session: { audio: { input: { format: { rate: null } }, output: { format: { rate: 24000 } } } } });
            log.readyAfter = talk.ready;

            // Active reply interrupted before response.done ignores late deltas and truncates after done.
            deliver({ type: 'response.created', response: { id: 'resp_1' } });
            arrive(0, 'item_a', 'resp_1');
            speaker.currentTime = .08;
            deliver({ type: 'input_audio_buffer.speech_started' });
            arrive(85, 'item_a', 'resp_1');
            log.sentBeforeDone = log.sent.length;
            deliver({ type: 'response.done', response: { id: 'resp_1', status: 'cancelled' } });

            // Failed reply discards partial audio and keeps the session open with the error text.
            deliver({ type: 'response.created', response: { id: 'resp_2' } });
            arrive(200, 'item_b', 'resp_2');
            deliver({ type: 'error', error: { type: 'response_failed', message: 'Voice failed.' } });
            deliver({ type: 'response.done', response: { id: 'resp_2', status: 'failed' } });
            log.afterFailure = { ready: talk.ready, playing: talk.playing.size, note: status.textContent };

            // Base64 PCM16 round-trip.
            const pcm = new Int16Array([-32768, -1, 0, 1234, 32767]);
            log.roundTrip = [...decodePcm(encodePcm(pcm))];
        """)
        self.assertFalse(log["readyBefore"])
        self.assertTrue(log["readyAfter"])
        self.assertEqual(log["sent"][0], {
            "type": "session.update",
            "session": {"type": "realtime", "audio": {"output": {"format": {"type": "audio/pcm", "rate": 24000}}}},
        })
        self.assertEqual(log["sentBeforeDone"], 1)
        self.assertEqual(log["sent"][1:], [
            {"type": "conversation.item.truncate", "item_id": "item_a", "content_index": 0, "audio_end_ms": 30},
        ])
        self.assertEqual(log["afterFailure"], {"ready": True, "playing": 0, "note": "Voice failed."})
        self.assertEqual(log["roundTrip"], [-32768, -1, 0, 1234, 32767])

    def test_wrong_confirmed_sample_rate_ends_the_session(self):
        log = self.run_page("""
            session = talk;
            deliver({ type: 'session.updated', session: { audio: { input: { format: { rate: null } }, output: { format: { rate: null } } } } });
            log.ended = { session, ready: talk.ready, note: status.textContent };
        """)
        self.assertEqual(log["ended"], {
            "session": None,
            "ready": False,
            "note": "Boubou did not confirm 16 kHz input and 24 kHz output.",
        })

    def test_page_uses_public_realtime_route_without_private_talk(self):
        page = PAGE.read_text("utf-8")
        self.assertIn("/v1/realtime", page)
        self.assertIn("openai-insecure-api-key.", page)
        self.assertNotIn("/talk", page)


if __name__ == "__main__":
    unittest.main()
