//! Streaming Zipformer2 transducers exported by icefall with 32-frame chunks,
//! decoded greedily as in sherpa-onnx. The caller owns all progress between
//! requests, so one worker can interleave recordings.
mod fbank;

use crate::{
    graph::cpu,
    inspect,
    protocol::{ZIP_LEFT, ZIP_STATE, ZIP_STRIDE, ZIP_WINDOW, ZIPFORMER},
    worker,
};
use anyhow::{Context, Result, bail, ensure};
use fbank::Fbank;
use ort::{
    session::{Session, SessionInputValue, SessionInputs},
    value::{Shape, TensorRef},
};

const MAX_AUDIO: usize = 600 * 16_000;
const MAX_TEXT: usize = 256 * 1024 - 1;
/// Silence that lets the encoder reach the last word.
const TAIL: usize = 660 * 16;
/// Feature frames: 10 ms hops, of which a step reads 45 and consumes 32.
const HOP: usize = 160;
const FRAMES: usize = 45;
const MELS: usize = 80;
/// 40 ms encoder frames per step.
const ENCODED: usize = ZIP_STRIDE / HOP / 4;
const HIDDEN: usize = 512;
/// The predictor sees the last two tokens. Upstream starts from these.
const START: [i64; 2] = [-1, 0];
/// `<blk>`, `<sos/eos>` and `<unk>` come first and produce no text.
const SPECIAL: usize = 3;

struct Request<'a> {
    last: bool,
    /// Empty at the start of a recording.
    state: &'a [u8],
    /// Later requests repeat the ZIP_LEFT samples before the cursor.
    pcm: Vec<i16>,
    steps: usize,
}

impl<'a> Request<'a> {
    fn parse(input: &'a [u8]) -> Result<Self> {
        let (&[last, size @ ..], rest) = input
            .split_first_chunk::<5>()
            .context("Truncated Zipformer request")?;
        let (state, pcm) = rest
            .split_at_checked(u32::from_le_bytes(size) as usize)
            .context("Truncated Zipformer state")?;
        let (pcm, tail) = pcm.as_chunks::<2>();
        let left = if state.is_empty() { 0 } else { ZIP_LEFT };
        let samples = pcm.len().saturating_sub(left);
        let (fits, steps) = match last {
            0 => (samples == ZIP_WINDOW, 1),
            1 => {
                let frames = (samples + TAIL + HOP / 2) / HOP;
                let steps = (frames - FRAMES) * HOP / ZIP_STRIDE + 1;
                ((1..=MAX_AUDIO).contains(&samples), steps)
            }
            _ => bail!("Invalid Zipformer request"),
        };
        ensure!(
            fits && tail.is_empty() && state.len() <= ZIP_STATE,
            "Invalid Zipformer input"
        );
        Ok(Self {
            last: last == 1,
            state,
            pcm: pcm.iter().copied().map(i16::from_le_bytes).collect(),
            steps,
        })
    }
}

/// Sent as the cache in f32, then `processed` and `tokens` in i64.
#[derive(Debug, PartialEq)]
struct State {
    cache: Vec<f32>,
    processed: i64,
    /// START, then every token recognized so far.
    tokens: Vec<i64>,
}

impl State {
    fn restore(bytes: &[u8], cache: usize, vocab: usize) -> Result<Self> {
        let (cache, rest) = bytes
            .split_at_checked(cache * 4)
            .context("Invalid Zipformer state")?;
        let (rest, tail) = rest.as_chunks::<8>();
        let rest: Vec<_> = rest.iter().copied().map(i64::from_le_bytes).collect();
        let (&processed, tokens) = rest.split_first().context("Invalid Zipformer state")?;
        let spoken = SPECIAL as i64..vocab as i64;
        ensure!(
            tail.is_empty()
                && processed >= 0
                && tokens
                    .strip_prefix(&START)
                    .is_some_and(|tokens| tokens.iter().all(|t| spoken.contains(t))),
            "Invalid Zipformer state"
        );
        let cache = cache.as_chunks::<4>().0.iter().copied();
        Ok(Self {
            cache: cache.map(f32::from_le_bytes).collect(),
            processed,
            tokens: tokens.to_vec(),
        })
    }

    fn bytes(&self) -> impl Iterator<Item = u8> {
        let integers = std::iter::once(&self.processed).chain(&self.tokens);
        let cache = self.cache.iter().flat_map(|x| x.to_le_bytes());
        cache.chain(integers.flat_map(|x| x.to_le_bytes()))
    }
}

pub struct Recognizer {
    encoder: Session,
    decoder: Session,
    joiner: Session,
    vocab: Vec<String>,
    /// Encoder caches for one recording, in graph order.
    shapes: Vec<Shape>,
    fbank: Fbank,
}

impl Recognizer {
    /// Takes the encoder, decoder, joiner and tokens.txt in order. The caller
    /// has checked each graph against its role.
    pub fn load(mut asset: impl FnMut() -> Result<Vec<u8>>) -> Result<Self> {
        let encoder = cpu(&asset()?, true, false)?;
        let decoder = cpu(&asset()?, true, false)?;
        let joiner = cpu(&asset()?, true, false)?;
        let tokens = asset()?;
        let vocab: Vec<_> = inspect::zipformer_tokens(&tokens)?
            .into_iter()
            .map(|piece| piece.replace('\u{2581}', " "))
            .collect();
        let width = joiner.outputs()[0].dtype().tensor_shape();
        ensure!(
            width.and_then(|s| s.last()) == Some(&(vocab.len() as i64)),
            "Incompatible Zipformer vocabulary"
        );
        // Values are passed by position, so each output must line up with the
        // input it replaces.
        let states = encoder.inputs().iter().zip(encoder.outputs()).skip(1);
        let mut shapes = states
            .map(|(input, output)| {
                let shape = input.dtype().tensor_shape();
                shape
                    .filter(|_| output.name().strip_prefix("new_") == Some(input.name()))
                    .map(|shape| Shape::new(shape.iter().map(|&d| d.max(1))))
            })
            .collect::<Option<Vec<_>>>()
            .context("Incompatible Zipformer state")?;
        shapes.pop();
        ensure!(
            encoder.inputs().last().map(|i| i.name()) == Some("processed_lens"),
            "Incompatible Zipformer state"
        );
        Ok(Self {
            encoder,
            decoder,
            joiner,
            vocab,
            shapes,
            fbank: Fbank::new(),
        })
    }

    pub fn serve(mut self) -> Result<()> {
        let limit = 5 + ZIP_STATE + 2 * MAX_AUDIO;
        worker::serve(ZIPFORMER, limit, |input, job| {
            if let Some(reply) = self.advance(input, || job.cancelled())? {
                job.send(&reply)?;
            }
            Ok(())
        })
    }

    /// Returns the text so far, NUL and the next state, which is empty after
    /// the last step. Returns nothing once cancelled.
    fn advance(&mut self, input: &[u8], cancelled: impl Fn() -> bool) -> Result<Option<Vec<u8>>> {
        let request = Request::parse(input)?;
        let cache = self.shapes.iter().map(Shape::num_elements).sum();
        let (mut state, start) = if request.state.is_empty() {
            let state = State {
                cache: vec![0.0; cache],
                processed: 0,
                tokens: START.to_vec(),
            };
            // Kaldi centers the first 25 ms frame on the first 10 ms hop.
            (state, -(ZIP_LEFT as isize))
        } else {
            (State::restore(request.state, cache, self.vocab.len())?, 0)
        };
        for step in 0..request.steps {
            if cancelled() {
                return Ok(None);
            }
            let start = start + (step * ZIP_STRIDE) as isize;
            self.step(&mut state, &self.fbank.window(&request.pcm, start))?;
        }
        if cancelled() {
            return Ok(None);
        }
        let tokens = &state.tokens[START.len()..];
        let mut text = String::new();
        for &id in tokens {
            let piece = &self.vocab[id as usize];
            ensure!(
                text.len() + piece.len() <= MAX_TEXT,
                "Oversized Zipformer text"
            );
            text.push_str(piece);
        }
        let mut reply = text.trim().as_bytes().to_vec();
        reply.push(0);
        if !request.last {
            let text = reply.len();
            reply.extend(state.bytes());
            ensure!(reply.len() - text <= ZIP_STATE, "Oversized Zipformer state");
        }
        Ok(Some(reply))
    }

    fn step(&mut self, state: &mut State, features: &[f32]) -> Result<()> {
        let mut inputs: Vec<SessionInputValue> = Vec::with_capacity(self.shapes.len() + 2);
        inputs.push(TensorRef::from_array_view(([1, FRAMES, MELS], features))?.into());
        let mut rest = &state.cache[..];
        for shape in &self.shapes {
            let (values, next) = rest.split_at(shape.num_elements());
            inputs.push(TensorRef::from_array_view((shape.clone(), values))?.into());
            rest = next;
        }
        let processed = [state.processed];
        inputs.push(TensorRef::from_array_view(([1], &processed[..]))?.into());
        let out = self.encoder.run(&inputs[..])?;

        let mut cache = Vec::with_capacity(state.cache.len());
        for (i, shape) in self.shapes.iter().enumerate() {
            let (actual, values) = out[i + 1].try_extract_tensor::<f32>()?;
            ensure!(
                actual == shape && values.iter().all(|x| x.is_finite()),
                "Unexpected Zipformer state"
            );
            cache.extend_from_slice(values);
        }
        let &[processed] = out[self.shapes.len() + 1].try_extract_tensor::<i64>()?.1 else {
            bail!("Unexpected Zipformer state");
        };
        let (shape, encoded) = out[0].try_extract_tensor::<f32>()?;
        ensure!(
            shape[..] == [1, ENCODED as i64, HIDDEN as i64]
                && encoded.iter().all(|x| x.is_finite()),
            "Unexpected Zipformer encoder output"
        );
        state.cache = cache;
        state.processed = processed;

        let mut context = predict(&mut self.decoder, &state.tokens)?;
        for frame in encoded.as_chunks::<HIDDEN>().0 {
            let inputs = ort::inputs![
                "encoder_out" => TensorRef::from_array_view(([1, HIDDEN], &frame[..]))?,
                "decoder_out" => TensorRef::from_array_view(([1, HIDDEN], &context[..]))?,
            ];
            let logits = row(&mut self.joiner, inputs, self.vocab.len())?;
            // First maximum, like NumPy.
            let token = (0..logits.len())
                .rev()
                .max_by(|&a, &b| logits[a].total_cmp(&logits[b]))
                .unwrap_or(0);
            if token >= SPECIAL {
                state.tokens.push(token as i64);
                context = predict(&mut self.decoder, &state.tokens)?;
            }
        }
        Ok(())
    }
}

fn predict(decoder: &mut Session, tokens: &[i64]) -> Result<Vec<f32>> {
    let last = &tokens[tokens.len() - START.len()..];
    let input = TensorRef::from_array_view(([1, START.len()], last))?;
    row(decoder, ort::inputs!["y" => input], HIDDEN)
}

/// Runs a graph with one output row of `width` values.
fn row<'i, 'v: 'i>(
    session: &mut Session,
    inputs: impl Into<SessionInputs<'i, 'v>>,
    width: usize,
) -> Result<Vec<f32>> {
    let out = session.run(inputs)?;
    let (shape, values) = out[0].try_extract_tensor::<f32>()?;
    ensure!(
        shape[..] == [1, width as i64] && values.iter().all(|x| x.is_finite()),
        "Unexpected Zipformer output"
    );
    Ok(values.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(last: u8, state: &[u8], pcm: &[i16]) -> Vec<u8> {
        let mut input = vec![last];
        input.extend((state.len() as u32).to_le_bytes());
        input.extend(state);
        input.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
        input
    }

    #[test]
    fn requests_hold_one_live_window_or_all_remaining_audio() {
        let steps = |last, state: &[u8], samples| {
            Request::parse(&request(last, state, &vec![0; samples]))
                .ok()
                .map(|r| r.steps)
        };
        let live = ZIP_WINDOW + ZIP_LEFT;
        assert_eq!(steps(0, &[], ZIP_WINDOW), Some(1));
        assert_eq!(steps(0, &[1], live), Some(1));
        for (state, samples) in [(&[][..], ZIP_WINDOW - 1), (&[], live), (&[1], ZIP_WINDOW)] {
            assert_eq!(steps(0, state, samples), None);
        }
        // 1 + 10560 samples of input and tail give 66 frames, one step.
        // 77 frames, from 1680 samples, are the first to fill a second one.
        for (samples, expected) in [(1, 1), (1679, 1), (1680, 2), (MAX_AUDIO, 1876)] {
            assert_eq!(steps(1, &[], samples), Some(expected));
        }
        assert_eq!(steps(1, &[1], ZIP_LEFT + 1680), Some(2));
        for (state, samples) in [(&[][..], 0), (&[1], ZIP_LEFT), (&[], MAX_AUDIO + 1)] {
            assert_eq!(steps(1, state, samples), None);
        }
        assert_eq!(steps(2, &[], ZIP_WINDOW), None);
        let mut input = request(0, &[], &[0; ZIP_WINDOW]);
        input.push(0);
        assert!(Request::parse(&input).is_err());
        assert!(Request::parse(&input[..4]).is_err());
        assert!(Request::parse(&[1, 9, 0, 0, 0, 1]).is_err());
    }

    #[test]
    fn restored_state_is_complete_and_names_only_spoken_tokens() -> Result<()> {
        let state = |tokens: &[i64]| State {
            cache: vec![0.5, -2.0],
            processed: 16,
            tokens: tokens.to_vec(),
        };
        let restore = |bytes: &[u8]| State::restore(bytes, 2, 500);
        let valid = state(&[-1, 0, 3, 499]);
        let bytes: Vec<_> = valid.bytes().collect();
        assert_eq!(restore(&bytes)?, valid);
        for end in [0, 7, 8, 16, 24, bytes.len() - 1] {
            assert!(restore(&bytes[..end]).is_err());
        }
        for tokens in [&[-1, 0, 2][..], &[-1, 0, 500], &[-1, 0, -1], &[3, 4]] {
            assert!(restore(&state(tokens).bytes().collect::<Vec<_>>()).is_err());
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires BOUBOU_TEST_ZIPFORMER with the left-128 int8 files, BOUBOU_TEST_ZIPFORMER_PCM with s16le 16 kHz speech and an ONNX Runtime library"]
    fn interleaved_live_steps_match_the_whole_recording() -> Result<()> {
        let dir = std::path::PathBuf::from(std::env::var("BOUBOU_TEST_ZIPFORMER")?);
        let suffix = "-epoch-99-avg-1-chunk-16-left-128.int8.onnx";
        let mut names = ["encoder", "decoder", "joiner"]
            .map(|role| format!("{role}{suffix}"))
            .into_iter()
            .chain(["tokens.txt".into()]);
        let mut recognizer =
            Recognizer::load(|| Ok(std::fs::read(dir.join(names.next().unwrap()))?))?;
        let pcm: Vec<_> = std::fs::read(std::env::var("BOUBOU_TEST_ZIPFORMER_PCM")?)?
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes)
            .collect();
        let run = |recognizer: &mut Recognizer, last, state: &[u8], pcm: &[i16]| {
            let reply = recognizer.advance(&request(last, state, pcm), || false)?;
            let reply = reply.context("Cancelled")?;
            let end = reply.iter().position(|&b| b == 0).context("Missing NUL")?;
            anyhow::Ok((reply[..end].to_vec(), reply[end + 1..].to_vec()))
        };
        let whole = run(&mut recognizer, 1, &[], &pcm)?;
        assert!(!whole.0.is_empty() && whole.1.is_empty());
        let mut expected = State {
            cache: vec![0.0; recognizer.shapes.iter().map(Shape::num_elements).sum()],
            processed: 0,
            tokens: START.to_vec(),
        };
        let (mut start, mut cursor, mut state) = (0, 0, Vec::new());
        while cursor + ZIP_WINDOW < pcm.len() {
            let live = &pcm[start..cursor + ZIP_WINDOW];
            state = run(&mut recognizer, 0, &state, live)?.1;
            // The same step within the whole recording leaves the same state.
            let window = cursor as isize - ZIP_LEFT as isize;
            let features = recognizer.fbank.window(&pcm, window);
            recognizer.step(&mut expected, &features)?;
            assert!(expected.bytes().eq(state.iter().copied()));
            assert_eq!(run(&mut recognizer, 1, &[], &[0; 16_000])?.0, b"");
            cursor += ZIP_STRIDE;
            start = cursor - ZIP_LEFT;
        }
        assert!(cursor > 0);
        assert_eq!(run(&mut recognizer, 1, &state, &pcm[start..])?, whole);
        let input = request(1, &[], &pcm);
        assert_eq!(recognizer.advance(&input, || true)?, None);
        Ok(())
    }
}
