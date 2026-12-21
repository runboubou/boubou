//! Check a possible interruption against the actual speaker output. Compare the
//! speech left by AEC, since the raw microphone also contains echo during real speech.
use crate::voice::{FRAME, START_FRAMES};
use std::collections::VecDeque;

// Average 16 kHz capture and 24 kHz playback down to 8 kHz. Search the last
// 240 ms of device and room delay for a copy of the 100 ms speech onset.
const ONSET: usize = START_FRAMES * FRAME / 2;
const DELAY: usize = 240 * 8;
// Leave room for a faint copy under independent speech after cancellation.
const ECHO_CORRELATION: f64 = 0.32;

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

    /// Number of onset frames through the last confirmed echo, or zero for speech.
    pub(crate) fn echo_frames(&self, preroll: &VecDeque<Vec<i16>>) -> usize {
        let mut mic = [0i16; ONSET];
        let frames = preroll.iter().skip(preroll.len() - START_FRAMES);
        for (sample, pair) in mic
            .iter_mut()
            .zip(frames.flat_map(|f| f.as_chunks::<2>().0))
        {
            *sample = ((i32::from(pair[0]) + i32::from(pair[1])) / 2) as i16;
        }
        // Weight each frame's signed correlation by its microphone energy.
        // AEC can change the gain between frames. The delay and polarity must
        // stay consistent, otherwise two different pitches can look like echo.
        let energy = |pcm: &[i16]| pcm.iter().map(|&s| i64::from(s).pow(2)).sum::<i64>() as f64;
        let frames = mic.as_chunks::<{ FRAME / 2 }>().0;
        let powers: [_; START_FRAMES] = std::array::from_fn(|i| energy(&frames[i]));
        let total = powers.iter().sum::<f64>();
        let mut best = ECHO_CORRELATION * total;
        let mut echo = 0;
        for window in self.0.windows(ONSET).rev() {
            let speaker = window.as_chunks::<{ FRAME / 2 }>().0;
            let scores: [_; START_FRAMES] = std::array::from_fn(|i| {
                let (voice, played) = (&frames[i], &speaker[i]);
                let dot = voice
                    .iter()
                    .zip(played)
                    .map(|(&m, &s)| i64::from(m) * i64::from(s))
                    .sum::<i64>();
                // Limit amplification of quiet playback between words to 6 dB.
                dot as f64 * (powers[i] / energy(played).max(1.0)).sqrt().min(2.0)
            });
            let score = scores.iter().sum::<f64>();
            if score.abs() > best {
                best = score.abs();
                // A mixed frame can be a word's first syllable. Trim only through
                // frames as correlated as the whole onset or mostly echo (r² >= 0.5).
                let cutoff = (best / total).min(std::f64::consts::FRAC_1_SQRT_2);
                echo = (0..START_FRAMES)
                    .rfind(|&i| powers[i] > 0.0 && scores[i] * score.signum() >= cutoff * powers[i])
                    .map_or(1, |i| i + 1);
            }
        }
        echo
    }
}

#[test]
fn nearby_pitches_and_inaudible_playback_do_not_veto_speech() {
    let tone = |frequency: f64, time: f64| {
        let phase = std::f64::consts::TAU * frequency * time;
        (3000.0 * (phase.sin() + 0.5 * (2.0 * phase).sin() + 0.25 * (3.0 * phase).sin())) as i16
    };
    let mut reference = Reference::new();
    for block in 0..34 {
        reference.render(&std::array::from_fn::<_, 240, _>(|i| {
            tone(150.0, (block * 240 + i) as f64 / 24_000.0)
        }));
    }
    let mic = |frequency| {
        (0..START_FRAMES)
            .map(|block| {
                (0..FRAME)
                    .map(|i| tone(frequency, (block * FRAME + i) as f64 / 16_000.0))
                    .collect()
            })
            .collect()
    };
    assert_eq!(reference.echo_frames(&mic(165.0)), 0);
    assert_eq!(reference.echo_frames(&mic(150.0)), START_FRAMES);
    reference.0.iter_mut().for_each(|s| *s /= 100);
    assert_eq!(reference.echo_frames(&mic(150.0)), 0);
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
    assert_eq!(reference.echo_frames(&mic), 0);
    for chunk in wave.as_chunks::<80>().0 {
        reference.render(&chunk.iter().flat_map(|&s| [s; 3]).collect::<Vec<_>>());
    }
    for _ in 0..24 {
        reference.render(&[0; 240]);
    }
    let queued = reference.clone();
    reference.render(&[0; 240]);
    assert_eq!(queued.echo_frames(&mic), START_FRAMES);
    assert_eq!(reference.echo_frames(&mic), 0);
}
