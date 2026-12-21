//! Check a possible interruption against the actual speaker output. Compare the
//! speech left by AEC, since the raw microphone also contains echo during real speech.
use crate::voice::{FRAME, START_FRAMES};
use std::collections::VecDeque;

// Average 16 kHz capture and 24 kHz playback down to 8 kHz. Search the last
// 240 ms of device and room delay for a copy of the 100 ms speech onset.
const ONSET: usize = START_FRAMES * FRAME / 2;
const DELAY: usize = 240 * 8;
// After cancellation a faint echo under independent speech should pass.
// A tenth of the onset energy corresponds to a correlation of about 0.32.
const ECHO_FRACTION: f64 = 0.10;

#[derive(Clone)]
pub(crate) struct Reference([i16; ONSET + DELAY]);

impl Reference {
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn new() -> Self {
        Self([0; ONSET + DELAY])
    }

    /// Each render block contains exactly 10 ms, including any silence.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn render(&mut self, pcm: &[i16]) {
        let n = pcm.len() / 3;
        self.0.copy_within(n.., 0);
        let start = self.0.len() - n;
        for (sample, chunk) in self.0[start..].iter_mut().zip(pcm.as_chunks::<3>().0) {
            *sample =
                ((i32::from(chunk[0]) + i32::from(chunk[1]) + i32::from(chunk[2])) / 3) as i16;
        }
    }

    pub(crate) fn matches(&self, preroll: &VecDeque<Vec<i16>>) -> bool {
        let mut mic = [0i16; ONSET];
        let frames = preroll.iter().skip(preroll.len() - START_FRAMES);
        for (sample, pair) in mic
            .iter_mut()
            .zip(frames.flat_map(|f| f.as_chunks::<2>().0))
        {
            *sample = ((i32::from(pair[0]) + i32::from(pair[1])) / 2) as i16;
        }
        // Estimate how much of the onset a delayed copy of playback explains.
        // Use a common delay across the five frames, allowing AEC to change
        // the residual gain and polarity in each. Silence explains nothing.
        let energy = |pcm: &[i16]| pcm.iter().map(|&s| i64::from(s).pow(2)).sum::<i64>();
        let threshold = ECHO_FRACTION * energy(&mic) as f64;
        self.0.windows(ONSET).rev().any(|window| {
            let mut explained = 0.0;
            for (voice, played) in mic
                .as_chunks::<{ FRAME / 2 }>()
                .0
                .iter()
                .zip(window.as_chunks::<{ FRAME / 2 }>().0)
            {
                let power = energy(played);
                if power > 0 {
                    let dot = voice
                        .iter()
                        .zip(played)
                        .map(|(&m, &s)| i64::from(m) * i64::from(s))
                        .sum::<i64>();
                    explained += (dot as f64).powi(2) / power as f64;
                }
            }
            explained > threshold
        })
    }
}

#[test]
fn matches_a_delayed_inverted_reply_until_it_leaves_the_history() {
    // An aperiodic waveform so only the correct lag matches.
    let mut seed = 3_u32;
    let wave: Vec<i16> = (0..ONSET)
        .map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 16) as i16
        })
        .collect();
    let mic: VecDeque<_> = wave
        .as_chunks::<{ FRAME / 2 }>()
        .0
        .iter()
        .map(|chunk| chunk.iter().flat_map(|s| [s / -4; 2]).collect())
        .collect();
    let mut reference = Reference::new();
    assert!(!reference.matches(&mic));
    for chunk in wave.as_chunks::<80>().0 {
        reference.render(&chunk.iter().flat_map(|&s| [s; 3]).collect::<Vec<_>>());
    }
    for _ in 0..24 {
        reference.render(&[0; 240]);
    }
    let queued = reference.clone();
    reference.render(&[0; 240]);
    assert!(queued.matches(&mic));
    assert!(!reference.matches(&mic));
}
