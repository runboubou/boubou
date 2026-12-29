//! Parakeet TDT 0.6B v3 int8 from istupakov/parakeet-tdt-0.6b-v3-onnx:
//! NeMo log-mel features, a FastConformer encoder and an LSTM prediction
//! network fused with the TDT joint, decoded greedily as in onnx-asr.
use crate::graph::{Io, graph};
use anyhow::{Context, Result, bail, ensure};
use ort::{
    session::{RunOptions, Session},
    value::{
        Tensor,
        TensorElementType::{Float32, Int32, Int64},
        TensorRef,
    },
};
use std::{ops::Range, sync::mpsc, thread, time::Duration};

/// SentencePiece pieces with `<blk>` last.
const VOCAB: usize = 8193;
const BLANK: usize = VOCAB - 1;
/// Logits for durations of 0 to 4 encoder frames follow the token logits.
const DURATIONS: usize = 5;
/// Tokens emitted on one frame before the search must advance.
const MAX_SYMBOLS: usize = 10;
const HIDDEN: i64 = 1024;
/// Hidden and cell state of the two 640-unit prediction LSTM layers.
const STATE: [usize; 3] = [2, 1, 640];
/// Samples per encoder frame: a 10 ms feature hop with 8× subsampling.
const FRAME: usize = 1280;
/// Encoder frames per window (30 s) and where a full window may end.
const WINDOW: usize = 375;
const CUT: Range<usize> = 250..362;
/// Per-feature normalization needs several frames. Pad shorter audio with silence.
const MIN_SAMPLES: usize = 16_000;

const PREPROCESSOR: [&[Io]; 2] = [
    &[
        ("waveforms", Float32, &[-1, -1]),
        ("waveforms_lens", Int64, &[-1]),
    ],
    &[
        ("features", Float32, &[-1, 128, -1]),
        ("features_lens", Int64, &[-1]),
    ],
];
const ENCODER: [&[Io]; 2] = [
    &[
        ("audio_signal", Float32, &[-1, 128, -1]),
        ("length", Int64, &[-1]),
    ],
    &[
        ("outputs", Float32, &[-1, HIDDEN, -1]),
        ("encoded_lengths", Int64, &[-1]),
    ],
];
const DECODER: [&[Io]; 2] = [
    &[
        ("encoder_outputs", Float32, &[-1, HIDDEN, -1]),
        ("targets", Int32, &[-1, -1]),
        ("target_length", Int32, &[-1]),
        ("input_states_1", Float32, &[2, -1, 640]),
        ("input_states_2", Float32, &[2, -1, 640]),
    ],
    &[
        (
            "outputs",
            Float32,
            &[-1, -1, -1, (VOCAB + DURATIONS) as i64],
        ),
        ("output_states_1", Float32, &[2, -1, 640]),
        ("output_states_2", Float32, &[2, -1, 640]),
    ],
];

/// (encoder frame, vocabulary index, predicted duration in frames)
type Token = (usize, usize, usize);

pub struct Recognizer {
    preprocessor: Session,
    encoder: Session,
    decoder: Session,
    vocab: Vec<String>,
}

impl Recognizer {
    /// Takes nemo128.onnx, the encoder, the decoder-joint and vocab.txt in
    /// order. Each graph's bytes are released once ONNX Runtime holds its copy.
    pub fn load(mut asset: impl FnMut() -> Result<Vec<u8>>) -> Result<Self> {
        let preprocessor = graph("preprocessor", &asset()?, PREPROCESSOR)?;
        let encoder = graph("encoder", &asset()?, ENCODER)?;
        let decoder = graph("decoder", &asset()?, DECODER)?;
        let vocab = vocabulary(str::from_utf8(&asset()?)?)?;
        Ok(Self {
            preprocessor,
            encoder,
            decoder,
            vocab,
        })
    }

    /// Windows of at most 30 s bound encoder memory. A full window ends in a
    /// pause between words and the next starts there, so each word is decoded
    /// once and whole. Check cancellation between graphs and decoder steps.
    pub fn recognize(
        &mut self,
        pcm: &[i16],
        cancelled: impl Fn() -> bool + Sync,
        checkpoint: impl Fn() -> bool,
    ) -> Result<String> {
        let mut text = String::new();
        let mut start = 0;
        loop {
            if cancelled() {
                return Ok(String::new());
            }
            let end = pcm.len().min(start + WINDOW * FRAME);
            let tokens = self.tokens(&pcm[start..end], &cancelled)?;
            if checkpoint() {
                return Ok(String::new());
            }
            let (keep, next) = if end == pcm.len() {
                (tokens.len(), 0)
            } else {
                cut(&tokens, &self.vocab)
            };
            text.extend(tokens[..keep].iter().map(|t| self.vocab[t.1].as_str()));
            if end == pcm.len() {
                return Ok(text.trim().to_owned());
            }
            start += next * FRAME;
        }
    }

    fn tokens(
        &mut self,
        pcm: &[i16],
        cancelled: &(impl Fn() -> bool + Sync),
    ) -> Result<Vec<Token>> {
        let mut audio: Vec<f32> = pcm.iter().map(|&s| f32::from(s) / 32768.0).collect();
        audio.resize(audio.len().max(MIN_SAMPLES), 0.0);
        let mut out = self.preprocessor.run(ort::inputs![
            "waveforms" => TensorRef::from_array_view(([1, audio.len()], &*audio))?,
            "waveforms_lens" => TensorRef::from_array_view(([1usize], &[audio.len() as i64][..]))?,
        ])?;
        let features = out
            .remove("features")
            .context("Missing Parakeet features")?;
        let lengths = out
            .remove("features_lens")
            .context("Missing Parakeet features")?;

        if cancelled() {
            return Ok(Vec::new());
        }
        let inputs = ort::inputs![
            "audio_signal" => &features,
            "length" => &lengths,
        ];
        // A 30-second encoder pass alone can exceed the host's reset grace.
        // Terminate this run only, and join the poller before the next graph.
        let options = RunOptions::new()?;
        let (out, stopped) = thread::scope(|scope| {
            let run = &options;
            let (done, wait) = mpsc::channel::<()>();
            let poller = scope.spawn(move || {
                let tick = Duration::from_millis(10);
                while let Err(mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(tick) {
                    if cancelled() {
                        return run.terminate().map(|_| true);
                    }
                }
                Ok(false)
            });
            let result = self.encoder.run_with_options(inputs, run);
            drop(done);
            (result, poller.join().unwrap())
        });
        let out = match (out, stopped?) {
            (Err(e), true) if e.code() == ort::ErrorCode::GenericFailure => return Ok(Vec::new()),
            (result, _) => result?,
        };
        let (shape, encoded) = out["outputs"].try_extract_tensor::<f32>()?;
        let (_, length) = out["encoded_lengths"].try_extract_tensor::<i64>()?;
        let (frames, total) = match (&shape[..], length) {
            (&[1, HIDDEN, total], &[frames]) if (0..=total).contains(&frames) => {
                (frames as usize, total as usize)
            }
            _ => bail!("Unexpected Parakeet encoder output"),
        };
        let hidden = HIDDEN as usize;
        // [1, hidden, total] to one contiguous hidden vector per frame.
        let encoded: Vec<f32> = (0..frames)
            .flat_map(|f| (0..hidden).map(move |d| encoded[d * total + f]))
            .collect();

        let zeros = || {
            Tensor::from_array((STATE, vec![0f32; STATE.iter().product()])).map(|t| t.into_dyn())
        };
        let mut state = (zeros()?, zeros()?);
        let decoder = &mut self.decoder;
        greedy(frames, cancelled, |frame, last| {
            let mut out = decoder.run(ort::inputs![
                "encoder_outputs" => TensorRef::from_array_view(([1, hidden, 1], &encoded[frame * hidden..][..hidden]))?,
                "targets" => TensorRef::from_array_view(([1usize, 1], &[last as i32][..]))?,
                "target_length" => TensorRef::from_array_view(([1usize], &[1i32][..]))?,
                "input_states_1" => &state.0,
                "input_states_2" => &state.1,
            ])?;
            let (_, logits) = out["outputs"].try_extract_tensor::<f32>()?;
            ensure!(
                logits.len() == VOCAB + DURATIONS,
                "Unexpected Parakeet joint output"
            );
            let token = argmax(&logits[..VOCAB]);
            let duration = argmax(&logits[VOCAB..]);
            // Only an emitted token advances the prediction network.
            if token != BLANK {
                state = (
                    out.remove("output_states_1")
                        .context("Missing Parakeet state")?,
                    out.remove("output_states_2")
                        .context("Missing Parakeet state")?,
                );
            }
            Ok((token, duration))
        })
    }
}

/// `piece id` lines in id order. SentencePiece marks word starts with ▁.
/// Control pieces such as `<unk>` or `<|en|>` produce no text.
fn vocabulary(text: &str) -> Result<Vec<String>> {
    let mut pieces = Vec::with_capacity(VOCAB);
    for (i, line) in text.lines().enumerate() {
        let (piece, id) = line
            .rsplit_once(' ')
            .context("Invalid Parakeet vocabulary")?;
        ensure!(id.parse::<usize>()? == i, "Invalid Parakeet vocabulary");
        pieces.push(piece);
    }
    ensure!(
        pieces.len() == VOCAB && pieces[BLANK] == "<blk>",
        "Incompatible Parakeet vocabulary"
    );
    Ok(pieces
        .into_iter()
        .map(|p| {
            if p.starts_with('<') && p.ends_with('>') {
                String::new()
            } else {
                p.replace('\u{2581}', " ")
            }
        })
        .collect())
}

/// Greedy TDT search. `joint(frame, last)` returns the best token and
/// duration given the last emitted token. A blank, or a frame that already
/// emitted MAX_SYMBOLS tokens, advances at least one frame.
fn greedy(
    frames: usize,
    cancelled: impl Fn() -> bool,
    mut joint: impl FnMut(usize, usize) -> Result<(usize, usize)>,
) -> Result<Vec<Token>> {
    let mut tokens: Vec<Token> = Vec::new();
    let (mut frame, mut emitted) = (0, 0);
    while frame < frames && !cancelled() {
        let last = tokens.last().map_or(BLANK, |t| t.1);
        let (token, duration) = joint(frame, last)?;
        if token != BLANK {
            tokens.push((frame, token, duration));
            emitted += 1;
        }
        if duration > 0 {
            frame += duration;
            emitted = 0;
        } else if token == BLANK || emitted == MAX_SYMBOLS {
            frame += 1;
            emitted = 0;
        }
    }
    Ok(tokens)
}

/// Ends a full window before the word that follows the widest pause among
/// word starts in CUT. Returns how many tokens to keep and the next window's
/// first frame, halfway through that pause. Without a word start there, the
/// window ends at CUT.end.
fn cut(tokens: &[Token], vocab: &[String]) -> (usize, usize) {
    let mut best = (tokens.partition_point(|t| t.0 < CUT.end), CUT.end, 0);
    for (i, &(frame, token, _)) in tokens.iter().enumerate() {
        if CUT.contains(&frame) && vocab[token].starts_with(' ') {
            // The previous token covers its frame plus its predicted duration.
            let spoken = i.checked_sub(1).map_or(0, |j| tokens[j].0 + tokens[j].2);
            let pause = frame.saturating_sub(spoken);
            if pause >= best.2 {
                best = (i, frame - pause / 2, pause);
            }
        }
    }
    (best.0, best.1)
}

/// First maximum, like NumPy.
fn argmax(values: &[f32]) -> usize {
    values
        .iter()
        .enumerate()
        .rev()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map_or(0, |(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tdt_search_follows_durations_and_bounds_tokens_per_frame() -> Result<()> {
        let mut calls = Vec::new();
        let joint = |frame, last| {
            calls.push((frame, last));
            Ok(match frame {
                0 => (5, 2),
                2 => (BLANK, 0),
                3 => (9, 0),
                _ => (BLANK, 3),
            })
        };
        let tokens = greedy(6, || false, joint)?;
        let mut expected = vec![(0, 5, 2)];
        expected.extend([(3, 9, 0); MAX_SYMBOLS]);
        assert_eq!(tokens, expected);
        // The joint sees the last emitted token, never a blank after one.
        assert_eq!(calls[..3], [(0, BLANK), (2, 5), (3, 5)]);
        assert_eq!(calls.len(), 3 + MAX_SYMBOLS);
        assert_eq!(calls.last(), Some(&(4, 9)));
        Ok(())
    }

    #[test]
    fn cancellation_stops_before_the_next_symbol_on_the_same_frame() -> Result<()> {
        let stopped = std::cell::Cell::new(false);
        let joint = |_, _| {
            assert!(!stopped.replace(true));
            Ok((5, 0))
        };
        greedy(1, || stopped.get(), joint)?;
        Ok(())
    }

    #[test]
    fn full_windows_end_in_the_widest_pause_between_whole_words() {
        let vocab = ["", " hel", "lo", " world", "."].map(String::from);
        let tokens = [
            (240, 1, 1),
            (242, 2, 2),
            (255, 3, 1), // 11 frames after "hello"
            (258, 4, 1),
            (300, 1, 1), // 41 frames after "world."
            (303, 2, 1),
            (340, 3, 2), // 36 frames after "hello"
            (370, 1, 1), // crosses the window end
            (373, 2, 1),
        ];
        assert_eq!(cut(&tokens, &vocab), (4, 280));
        // Silence or a lone word before CUT ends the window at CUT.end.
        assert_eq!(cut(&[(100, 1, 1), (370, 1, 1)], &vocab), (1, CUT.end));
    }

    #[test]
    #[ignore = "requires BOUBOU_TEST_PARAKEET with the istupakov int8 files and an ONNX Runtime library"]
    fn graphs_are_checked_and_silence_of_any_length_yields_no_text() -> Result<()> {
        let dir = std::path::PathBuf::from(std::env::var("BOUBOU_TEST_PARAKEET")?);
        let load = |names: [&str; 4]| {
            let mut names = names.into_iter();
            Recognizer::load(|| Ok(std::fs::read(dir.join(names.next().unwrap()))?))
        };
        let encoder = "encoder-model.int8.onnx";
        let decoder = "decoder_joint-model.int8.onnx";
        assert!(load(["nemo128.onnx", decoder, encoder, "vocab.txt"]).is_err());
        let mut recognizer = load(["nemo128.onnx", encoder, decoder, "vocab.txt"])?;
        for len in [1, 16_000, 75 * 16_000] {
            assert_eq!(recognizer.recognize(&vec![0; len], || false, || false)?, "");
        }
        assert_eq!(
            recognizer.recognize(&vec![0; 16_000], || true, || true)?,
            ""
        );
        Ok(())
    }
}
