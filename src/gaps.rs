//! Counts the silence inside a reply while it plays. Every player has a `Meter`. The session
//! loop takes what it found and prints it with `BOUBOU_TRACE=1`, as numbers only.
//! `Hold` prevents short gaps. `Items` knows how much of a stopped reply was heard.

use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Samples per millisecond at 24 kHz.
const MS: usize = 24;

/// The speech that must be there before a reply starts, and again after a gap.
const RESERVE: usize = 120 * MS;
/// Speech waits this long for more, so that a lost end can never silence it.
const PATIENCE: Duration = Duration::from_millis(500);

/// Reply speech that its player has no room for yet. `None` is the end of a reply.
pub(crate) type Chunks = VecDeque<Option<Vec<i16>>>;

/// Holds speech back until a short stall behind it cannot be heard. Every reply needs a new one.
#[derive(Default)]
pub(crate) struct Hold {
    /// The reply plays until the player runs dry.
    released: bool,
    /// How much of it waits, and since when.
    waiting: Option<(usize, Instant)>,
}

impl Hold {
    /// Whether the speech at the front of `chunks` still has to wait. The player already has the
    /// first `offset` samples of it, and `scheduled` samples left to play.
    pub(crate) fn keeps(
        &mut self,
        chunks: &Chunks,
        offset: usize,
        scheduled: usize,
        now: Instant,
    ) -> bool {
        if self.released && scheduled > 0 {
            return false;
        }
        let reply = chunks.iter().map_while(Option::as_ref);
        let waiting = reply.map(Vec::len).sum::<usize>() - offset;
        let since = match self.waiting {
            Some((before, since)) if before == waiting => since,
            _ => now,
        };
        self.released = chunks.iter().any(Option::is_none)
            || scheduled + waiting >= RESERVE
            || now.saturating_duration_since(since) >= PATIENCE;
        self.waiting = (!self.released).then_some((waiting, since));
        !self.released
    }
}

/// Marks the events that tell the runner how much of a stopped reply was heard. It may refuse one.
pub(crate) const HEARD: &str = "boubou-heard";
/// The runner forgets the audio of older items too.
const ITEMS_KEPT: usize = 32;

/// The conversation items of the latest speech, each with its samples so far.
#[derive(Default)]
pub(crate) struct Items(VecDeque<(String, usize)>);

impl Items {
    pub(crate) fn push(&mut self, item: &str, samples: usize) {
        if self.0.back().is_none_or(|(last, _)| last != item) {
            if self.0.len() == ITEMS_KEPT {
                self.0.pop_front();
            }
            self.0.push_back((item.to_owned(), 0));
        }
        self.0.back_mut().expect("the item of this speech").1 += samples;
    }

    /// What the runner has to know about a stop that left the last `unplayed` samples unheard:
    /// how much of each item that did not play whole was heard. No item means that all was.
    pub(crate) fn heard(self, mut unplayed: usize) -> Vec<Value> {
        let mut heard = Vec::new();
        for (item, samples) in self.0.into_iter().rev() {
            if unplayed == 0 {
                break;
            }
            let cut = samples.min(unplayed);
            unplayed -= cut;
            heard.push(json!({
                "type": "conversation.item.truncate", "event_id": HEARD, "item_id": item,
                "content_index": 0, "audio_end_ms": (samples - cut) / MS
            }));
        }
        heard.reverse();
        heard
    }
}

/// Cancels the reply. `stopped` means that the user did it. If they heard nothing yet, the runner
/// then tells the model that the request is cancelled. It is false if the user may only have paused,
/// or if the reply failed or was replaced.
pub(crate) fn cancel(stopped: bool) -> Value {
    let mut event = json!({"type": "response.cancel"});
    if stopped {
        event["event_id"] = "boubou-stopped".into();
    }
    event
}

/// What a player found since it was last asked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stats {
    /// The first audible sample of a reply left the queue, not yet the speaker. A Mac and a phone
    /// report only finished buffers, so there it is up to one buffer of 100 ms late.
    First,
    /// A reply played to its end or was stopped.
    Reply(Reply),
}

/// Lengths are in samples.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Reply {
    /// How often the player ran dry between the first and the last sample.
    pub gaps: usize,
    pub gap: usize,
    pub longest: usize,
    /// The least that was queued while more of the reply was to come. For a reply that was
    /// queued whole, its length. Up to one buffer too high on a Mac and a phone.
    pub low: usize,
    /// How often the device itself got audio too late. Only ALSA tells: cpal 0.18.2 reports no
    /// late output on Windows.
    pub device_xruns: Option<usize>,
}

/// Prints everything that `take` still has. Call it outside the audio callback.
pub(crate) fn report(mut take: impl FnMut() -> Option<Stats>) {
    while let Some(stats) = take() {
        match stats {
            Stats::First => crate::trace("playback.first", format_args!("")),
            Stats::Reply(reply) => crate::trace("playback.reply", format_args!("{reply}")),
        }
    }
}

impl std::fmt::Display for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "gaps={} gap_ms={} longest_ms={} low_ms={}",
            self.gaps,
            self.gap / MS,
            self.longest / MS,
            self.low / MS
        )?;
        if let Some(xruns) = self.device_xruns {
            write!(f, " device_xruns={xruns}")?;
        }
        Ok(())
    }
}

/// Cuts a player's queue to a fade of 5 ms, so that a stop does not click. Before it, a Linux
/// speaker plays up to 40 ms from its own buffer, and a stop should be silent within 50 ms.
/// The fade belongs to no reply. Returns its length.
#[cfg(any(not(target_os = "macos"), test))]
pub(crate) fn fade(queue: &mut VecDeque<i16>) -> usize {
    queue.truncate(5 * MS);
    let length = queue.len();
    for (left, sample) in (0..length).rev().zip(queue) {
        *sample = (i32::from(*sample) * left as i32 / length as i32) as i16;
    }
    length
}

/// Keeps a player open while a fade plays, so that closing it right after a stop does not click.
/// It has to be the player's first field, because fields drop in order.
#[cfg(any(not(target_os = "macos"), test))]
#[derive(Default)]
pub(crate) struct Tail(Option<Instant>);

#[cfg(any(not(target_os = "macos"), test))]
impl Tail {
    /// The longest device buffer, 120 ms for a Linux speaker chosen by name, then the fade.
    const LENGTH: Duration = Duration::from_millis(150);

    /// A stop has just begun its fade.
    pub(crate) fn begin(&mut self) {
        self.0 = Some(Instant::now() + Self::LENGTH);
    }
}

#[cfg(any(not(target_os = "macos"), test))]
impl Drop for Tail {
    fn drop(&mut self) {
        if let Some(silent) = self.0 {
            std::thread::sleep(silent.saturating_duration_since(Instant::now()));
        }
    }
}

/// Follows the replies in a player's queue. The session adds and removes them. An audio callback
/// only updates counts.
pub(crate) struct Meter {
    replies: VecDeque<Playing>,
    /// Whether the player calls `underran`.
    pub(crate) reports_xruns: bool,
}

#[derive(Default)]
struct Playing {
    stats: Reply,
    /// Samples that have left the queue, and that still wait there.
    taken: usize,
    queued: usize,
    /// Where the first audible sample is.
    first: Option<usize>,
    told: bool,
    /// It has begun to play, and has played since audio was last added.
    began: bool,
    drained: bool,
    /// The silence since its last sample, which is a gap only once more of it follows.
    dry: usize,
    finished: bool,
}

impl Playing {
    fn count(&mut self, gap: usize) {
        self.stats.gaps += 1;
        self.stats.gap += gap;
        self.stats.longest = self.stats.longest.max(gap);
        self.stats.low = 0;
    }
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            // Rarely grows, and then only on the session's thread.
            replies: VecDeque::with_capacity(16),
            reports_xruns: false,
        }
    }
}

impl Meter {
    /// Audio was queued. It continues the last reply, unless that was finished or stopped.
    pub(crate) fn push(&mut self, pcm: &[i16]) {
        if pcm.is_empty() {
            return;
        }
        if self.replies.back().is_none_or(|reply| reply.finished) {
            let mut reply = Playing::default();
            reply.stats.device_xruns = self.reports_xruns.then_some(0);
            self.replies.push_back(reply);
        }
        let reply = self.replies.back_mut().expect("an open reply");
        if reply.first.is_none() {
            let audible = pcm.iter().position(|&sample| sample != 0);
            reply.first = audible.map(|at| reply.taken + reply.queued + at);
        }
        if !reply.began {
            reply.stats.low = reply.queued + pcm.len();
        } else if std::mem::take(&mut reply.drained) {
            reply.stats.low = reply.stats.low.min(reply.queued);
        }
        reply.queued += pcm.len();
    }

    /// The last reply has no more audio.
    pub(crate) fn finish(&mut self) {
        if let Some(reply) = self.replies.back_mut() {
            reply.finished = true;
        }
    }

    /// The queue was dropped.
    pub(crate) fn clear(&mut self) {
        self.replies.retain_mut(|reply| {
            reply.queued = 0;
            reply.finished = true;
            reply.began
        });
    }

    /// The first reply in the queue is playing, though the player has not reported any of it.
    pub(crate) fn playing(&mut self) {
        if let Some(reply) = self.replies.iter_mut().find(|reply| reply.queued > 0) {
            (reply.began, reply.drained) = (true, true);
        }
    }

    /// This many samples left the queue, and then it was dry for `dry` samples.
    pub(crate) fn played(&mut self, mut count: usize, dry: usize) {
        for reply in &mut self.replies {
            let own = count.min(reply.queued);
            count -= own;
            if own > 0 {
                let gap = std::mem::take(&mut reply.dry);
                if gap > 0 {
                    reply.count(gap);
                }
                reply.queued -= own;
                reply.taken += own;
                (reply.began, reply.drained) = (true, true);
            }
            if reply.began {
                reply.dry += dry;
            }
        }
    }

    /// The player itself found a gap before audio that is still queued.
    pub(crate) fn gap(&mut self, samples: usize) {
        if samples > 0
            && let Some(reply) = self.replies.iter_mut().find(|reply| reply.queued > 0)
        {
            reply.count(samples);
        }
    }

    /// The device got audio too late this often, whatever was queued.
    #[cfg(any(not(target_os = "macos"), test))]
    pub(crate) fn underran(&mut self, count: usize) {
        let playing = |reply: &&mut Playing| reply.began && (reply.queued > 0 || !reply.finished);
        if let Some(reply) = self.replies.iter_mut().find(playing)
            && let Some(xruns) = &mut reply.stats.device_xruns
        {
            *xruns += count;
        }
    }

    /// The next thing to report, in the order of the replies.
    pub(crate) fn take(&mut self) -> Option<Stats> {
        let reply = self.replies.front_mut()?;
        if !reply.told && reply.first.is_some_and(|first| first < reply.taken) {
            reply.told = true;
            return Some(Stats::First);
        }
        if !reply.finished || reply.queued > 0 {
            return None;
        }
        let reply = self.replies.pop_front()?;
        Some(Stats::Reply(reply.stats))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One device callback.
    const TICK: usize = 10 * MS;

    /// Plays `ms` with a callback every 10 ms, as a device does whether audio is there or not.
    fn wait(meter: &mut Meter, queue: &mut usize, ms: usize) {
        for _ in 0..ms / 10 {
            let count = (*queue).min(TICK);
            *queue -= count;
            meter.played(count, TICK - count);
        }
    }

    fn push(meter: &mut Meter, queue: &mut usize, ms: usize) {
        meter.push(&vec![1; ms * MS]);
        *queue += ms * MS;
    }

    fn lines(meter: &mut Meter) -> Vec<String> {
        std::iter::from_fn(|| meter.take())
            .map(|stats| match stats {
                Stats::First => "first".into(),
                Stats::Reply(reply) => reply.to_string(),
            })
            .collect()
    }

    #[test]
    fn a_stop_cuts_the_newest_items_first() {
        // The samples of each item, how many of all were not heard, and what was of each cut item.
        type Case<'a> = (&'a [(&'a str, usize)], usize, &'a [(&'a str, usize)]);
        let cases: &[Case] = &[
            (&[("a", 2_400)], 0, &[]),
            (&[("a", 2_400)], 1, &[("a", 99)]),
            (&[("a", 2_400)], 2_400, &[("a", 0)]),
            (&[("a", 1_200), ("a", 1_200)], 1_800, &[("a", 25)]),
            (&[("a", 2_400), ("b", 240)], 240, &[("b", 0)]),
            (&[("a", 2_400), ("b", 240)], 1_440, &[("a", 50), ("b", 0)]),
            // Speech without an item is dropped too.
            (&[("a", 240)], 9_999, &[("a", 0)]),
            (&[], 240, &[]),
        ];
        for (speech, unplayed, expected) in cases {
            let mut items = Items::default();
            for (item, samples) in *speech {
                items.push(item, *samples);
            }
            let expected: Vec<_> = (expected.iter())
                .map(|(item, ms)| {
                    json!({"type": "conversation.item.truncate", "event_id": HEARD,
                        "item_id": item, "content_index": 0, "audio_end_ms": ms})
                })
                .collect();
            assert_eq!(items.heard(*unplayed), expected, "{speech:?} {unplayed}");
        }

        let mut items = Items::default();
        (0..=ITEMS_KEPT).for_each(|item| items.push(&item.to_string(), 1));
        let heard = items.heard(usize::MAX);
        assert_eq!(
            (heard.len(), &heard[0]["item_id"]),
            (ITEMS_KEPT, &json!("1"))
        );
    }

    #[test]
    fn a_stop_keeps_five_milliseconds_and_ramps_them_to_silence() {
        for (queued, expected) in [(4_800, 120), (120, 120), (3, 3), (0, 0)] {
            let mut queue: VecDeque<i16> = vec![i16::MIN; queued].into();
            assert_eq!(fade(&mut queue), expected);
            let step = 32_768.0 / expected as f64;
            for (at, &sample) in queue.iter().enumerate() {
                let ramp = step * (expected - 1 - at) as f64;
                assert!((f64::from(sample) + ramp).abs() < 1.0, "{at}: {sample}");
            }
            assert_eq!(queue.len(), expected);
        }
    }

    #[test]
    fn a_player_that_closes_after_a_stop_waits_for_the_fade() {
        let mut tail = Tail::default();
        let stopped = Instant::now();
        tail.begin();
        drop(tail);
        assert!(stopped.elapsed() >= Tail::LENGTH);
    }

    #[test]
    fn a_stall_is_one_gap_on_an_empty_queue_and_only_a_lower_reserve_under_queued_speech() {
        for stall in [10, 50, 100, 250] {
            for (reserve, expected) in [
                (
                    0,
                    format!("gaps=1 gap_ms={stall} longest_ms={stall} low_ms=0"),
                ),
                (
                    300,
                    format!("gaps=0 gap_ms=0 longest_ms=0 low_ms={}", 300 - stall),
                ),
            ] {
                let (mut meter, mut queue) = (Meter::default(), 0);
                push(&mut meter, &mut queue, 100 + reserve);
                wait(&mut meter, &mut queue, 100 + stall);
                push(&mut meter, &mut queue, 400);
                wait(&mut meter, &mut queue, 1_000);
                // The end can come long after the last sample.
                meter.finish();
                wait(&mut meter, &mut queue, 500);
                assert_eq!(lines(&mut meter), ["first".to_owned(), expected]);
            }
        }
    }

    #[test]
    fn gaps_add_up_and_the_longest_stands() {
        let (mut meter, mut queue) = (Meter::default(), 0);
        for stall in [50, 100, 10, 0] {
            push(&mut meter, &mut queue, 100);
            wait(&mut meter, &mut queue, 100 + stall);
        }
        meter.finish();
        assert_eq!(
            lines(&mut meter),
            ["first", "gaps=3 gap_ms=160 longest_ms=100 low_ms=0"]
        );
    }

    #[test]
    fn idle_time_an_end_and_a_stop_count_nothing() {
        let (mut meter, mut queue) = (Meter::default(), 0);
        wait(&mut meter, &mut queue, 1_000);
        meter.finish();
        meter.clear();
        assert_eq!(lines(&mut meter), [""; 0], "nothing has played");

        // A stop while audio is queued, and one while the player is dry.
        for played in [100, 400] {
            push(&mut meter, &mut queue, 200);
            wait(&mut meter, &mut queue, played);
            meter.clear();
            queue = 0;
            // The runner ends a stopped reply later.
            wait(&mut meter, &mut queue, 500);
            meter.finish();
            assert_eq!(
                lines(&mut meter),
                ["first", "gaps=0 gap_ms=0 longest_ms=0 low_ms=200"]
            );
        }

        // One that never began gives no line.
        push(&mut meter, &mut queue, 200);
        meter.clear();
        assert_eq!(lines(&mut meter), [""; 0]);
    }

    #[test]
    fn queued_replies_are_reported_apart_and_the_wait_between_them_is_no_gap() {
        for wait_between in [0, 300] {
            let (mut meter, mut queue) = (Meter::default(), 0);
            push(&mut meter, &mut queue, 100);
            meter.finish();
            wait(&mut meter, &mut queue, wait_between);
            push(&mut meter, &mut queue, 100);
            meter.finish();
            wait(&mut meter, &mut queue, 200);
            let reply = "gaps=0 gap_ms=0 longest_ms=0 low_ms=100";
            assert_eq!(lines(&mut meter), ["first", reply, "first", reply]);
        }
    }

    #[test]
    fn the_first_sample_is_the_first_one_that_can_be_heard() {
        let mut meter = Meter::default();
        meter.push(&[0; TICK]);
        meter.push(&[0, 0, 5]);
        meter.played(TICK + 2, 0);
        assert_eq!(meter.take(), None);
        meter.played(1, 0);
        assert_eq!(meter.take(), Some(Stats::First));
        assert_eq!(meter.take(), None);

        // A silent reply still ends.
        let mut meter = Meter::default();
        meter.push(&[0; TICK]);
        meter.finish();
        meter.played(TICK, 0);
        assert!(matches!(meter.take(), Some(Stats::Reply(_))));
        assert_eq!(meter.take(), None);
    }

    #[test]
    fn device_underruns_count_only_during_a_reply() {
        let mut meter = Meter {
            reports_xruns: true,
            ..Meter::default()
        };
        meter.underran(5);
        meter.push(&[1; 2 * TICK]);
        meter.underran(5);
        meter.played(TICK, 0);
        meter.underran(2);
        meter.finish();
        meter.played(TICK, 0);
        meter.underran(5);
        assert_eq!(
            lines(&mut meter),
            [
                "first",
                "gaps=0 gap_ms=0 longest_ms=0 low_ms=20 device_xruns=2"
            ]
        );
    }
}
