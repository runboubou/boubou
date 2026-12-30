//! Checks for untrusted model files, shared by Runtime before it accepts them
//! and by the worker before ONNX Runtime parses them. Anything outside the
//! subset of `onnx.proto` used by these readers is refused, including external
//! and sparse tensors, local functions and training graphs.
use Value::{Bytes, Fixed, Int};
use anyhow::{Context, Result, bail, ensure};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};

/// Nodes, names and shapes. Observed exports need up to 19 MB.
const MAX_STRUCTURE: u64 = 32 << 20;
const MAX_NODES: usize = 16_384;
const MAX_DEPTH: usize = 4;
const MAX_RANK: usize = 8;
const MAX_OUTLETS: usize = 64;
const MAX_NAME: u64 = 1024;

// Deterministic tensor operators, with `If` for Silero's two sample rates.
const STANDARD: &str = "Abs Add And Atan Cast Clip Concat Constant ConstantOfShape Conv \
    ConvInteger ConvTranspose Cos CumSum DequantizeLinear Div DynamicQuantizeLinear Equal Erf Exp \
    Expand Floor Gather GatherElements GatherND Gelu Gemm Greater GreaterOrEqual Identity If \
    InstanceNormalization LSTM LayerNormalization LeakyRelu Less LessOrEqual Log MatMul \
    MatMulInteger Max Min Mul Neg NonZero Not Or Pad Pow QLinearConv QLinearMatMul QuantizeLinear \
    Range Reciprocal ReduceMax ReduceMean ReduceProd ReduceSum ReduceSumSquare Relu Reshape Resize \
    Round STFT ScatterElements ScatterND Shape Sigmoid Sin Size Slice Softmax Split Sqrt Squeeze \
    Sub Tanh Tile TopK Transpose Unsqueeze Where";
// Kokoro 1.1 aligns durations in a loop and adds noise.
const KOKORO: &str = "ConcatFromSequence Loop RandomNormalLike RandomUniformLike SequenceAt \
    SequenceEmpty SequenceInsert SplitToSequence";
const MICROSOFT: &str = "DynamicQuantizeLSTM FastGelu FusedMatMul MatMulNBits QLinearAdd \
    QLinearConcat QLinearLeakyRelu QLinearSigmoid SkipLayerNormalization";

/// Name, element type and dimensions. A symbolic axis accepts a fixed feed.
/// -1 allows any output length. Variable input lengths require a symbolic axis.
type Io = (&'static str, u64, &'static [i64]);
const VARIABLE: i64 = -2;
const F32: u64 = 1;
const I32: u64 = 6;
const I64: u64 = 7;

/// Largest file, exact inputs and required outputs. A repeated name lists
/// alternative layouts.
fn profile(role: &str) -> Result<(u64, &'static [Io], &'static [Io])> {
    Ok(match role {
        "silero" => (
            16 << 20,
            &[
                // One window with the previous 64 samples prepended.
                ("input", F32, &[1, 64 + 512]),
                ("state", F32, &[2, 1, 128]),
                ("sr", I64, &[]),
            ],
            &[("output", F32, &[1, 1]), ("stateN", F32, &[2, 1, 128])],
        ),
        "kokoro" => (
            512 << 20,
            &[
                ("input_ids", I64, &[1, VARIABLE]),
                ("style", F32, &[1, 256]),
                ("speed", F32, &[1]),
            ],
            &[("waveform", F32, &[1, -1]), ("waveform", F32, &[-1])],
        ),
        "features" => (
            16 << 20,
            &[
                ("waveforms", F32, &[1, VARIABLE]),
                ("waveforms_lens", I64, &[1]),
            ],
            &[
                ("features", F32, &[1, 128, -1]),
                ("features_lens", I64, &[1]),
            ],
        ),
        "encoder" => (
            1 << 30,
            &[
                ("audio_signal", F32, &[1, 128, VARIABLE]),
                ("length", I64, &[1]),
            ],
            &[
                ("outputs", F32, &[1, 1024, -1]),
                ("encoded_lengths", I64, &[1]),
            ],
        ),
        "decoder" => (
            128 << 20,
            &[
                ("encoder_outputs", F32, &[1, 1024, 1]),
                ("targets", I32, &[1, 1]),
                ("target_length", I32, &[1]),
                ("input_states_1", F32, &[2, 1, 640]),
                ("input_states_2", F32, &[2, 1, 640]),
            ],
            &[
                ("outputs", F32, &[1, 1, 1, -1]),
                ("output_states_1", F32, &[2, 1, 640]),
                ("output_states_2", F32, &[2, 1, 640]),
            ],
        ),
        // `zipformer` lists the exact layouts.
        "zipformer_encoder" => (128 << 20, &[], &[]),
        "zipformer_decoder" => (4 << 20, &[], &[]),
        "zipformer_joiner" => (2 << 20, &[], &[]),
        _ => bail!("Unknown ONNX role {role}"),
    })
}

/// Model symbols of the streaming Zipformer2 export, before `#0` and `#1`.
const ZIPFORMER_SYMBOLS: usize = 500;

/// Accepted inputs and outputs of a Zipformer2 graph, in feed order. The reader
/// takes its state layout from them, so sizes must be literal. A negative size
/// may also be symbolic, as exported for the batch and inferred output lengths.
fn zipformer(role: &str) -> Vec<[Vec<Outlet>; 2]> {
    let io = |name: &str, kind, dims: &[i64]| (name.to_owned(), kind, dims.to_vec());
    match role {
        "zipformer_encoder" => [128, 64]
            .map(|left| [zipformer_state(left, false), zipformer_state(left, true)])
            .into(),
        "zipformer_decoder" => vec![[
            vec![io("y", I64, &[-1, 2])],
            vec![io("decoder_out", F32, &[-1, 512])],
        ]],
        "zipformer_joiner" => vec![[
            vec![
                io("encoder_out", F32, &[-1, 512]),
                io("decoder_out", F32, &[-1, 512]),
            ],
            vec![io("logit", F32, &[-1, ZIPFORMER_SYMBOLS as i64])],
        ]],
        _ => Vec::new(),
    }
}

/// One side of the 16-layer encoder: 45 feature frames in or 8 encoded frames
/// out, then the state. `left` is the context of the first stack in frames.
fn zipformer_state(left: i64, output: bool) -> Vec<Outlet> {
    let (prefix, sign, first) = if output {
        ("new_", -1, ("encoder_out", vec![-1, -8, 512]))
    } else {
        ("", 1, ("x", vec![-1, 45, 80]))
    };
    let mut state = Vec::new();
    // Layers, downsampling, attention heads, width and convolution history.
    for (layers, factor, heads, width, history) in [
        (2, 1, 4, 192, 15),
        (2, 2, 4, 256, 15),
        (3, 4, 4, 384, 7),
        (4, 8, 8, 512, 7),
        (3, 4, 4, 384, 7),
        (2, 2, 4, 256, 15),
    ] {
        let left = sign * left / factor;
        for _ in 0..layers {
            let layer = state.len() / 6;
            state.extend(
                [
                    ("key", vec![left, -1, 32 * heads]),
                    ("nonlin_attn", vec![1, -1, left, width * 3 / 4]),
                    ("val1", vec![left, -1, 12 * heads]),
                    ("val2", vec![left, -1, 12 * heads]),
                    ("conv1", vec![-1, width, history]),
                    ("conv2", vec![-1, width, history]),
                ]
                .map(|(name, dims)| (format!("{prefix}cached_{name}_{layer}"), F32, dims)),
            );
        }
    }
    let embed = vec![-1, sign * 128, sign * 3, sign * 19];
    state.insert(0, (first.0.to_owned(), F32, first.1));
    state.push((format!("{prefix}embed_states"), F32, embed));
    state.push((format!("{prefix}processed_lens"), I64, vec![-1]));
    state
}

/// Check the reader layout, skip tensor bodies and rewind the handle.
/// Return the width of the named joint output for the TDT decoder.
pub fn stream(
    mut file: impl Read + Seek,
    role: &str,
    check: &dyn Fn() -> Result<()>,
) -> Result<Option<i64>> {
    let (size, inputs, outputs) = profile(role)?;
    ensure!(
        file.seek(SeekFrom::End(0))? <= size,
        "Oversized ONNX {role}"
    );
    let scan = Scan::model(&mut file, role, check)?;
    ensure!(
        !scan.kokoro || scan.symbols,
        "Missing Kokoro symbol embedding"
    );
    let compatible = if role.starts_with("zipformer_") {
        scan.integer_matmul
            && scan.signed_weights
            && zipformer(role).iter().any(|[inputs, outputs]| {
                exact(&scan.inputs, inputs) && exact(&scan.outputs, outputs)
            })
    } else {
        scan.inputs.len() == inputs.len()
            && fits(&scan.inputs, inputs)
            && fits(&scan.outputs, outputs)
    };
    ensure!(compatible, "Incompatible ONNX {role}");
    let width = scan
        .outputs
        .iter()
        .find(|(name, ..)| name == "outputs")
        .and_then(|(_, _, shape)| shape.last())
        .copied();
    file.rewind()?;
    Ok(width)
}

/// Logits for durations of 0 to 4 encoder frames follow the token logits.
pub const DURATIONS: usize = 5;

/// TDT pieces from `piece id` lines in id order with `<blk>` last, matching
/// the joint output of `decoder`.
pub fn vocabulary(joint: Option<i64>, text: &[u8]) -> Result<Vec<&str>> {
    let mut pieces = Vec::new();
    for (i, line) in str::from_utf8(text)?.lines().enumerate() {
        let (piece, id) = line.rsplit_once(' ').context("Invalid TDT vocabulary")?;
        ensure!(id.parse() == Ok(i), "Invalid TDT vocabulary");
        ensure!(
            i < 8193 && !piece.is_empty(),
            "Unexpected TDT vocabulary size or empty piece"
        );
        pieces.push(piece);
    }
    let width = (pieces.len() + DURATIONS) as i64;
    ensure!(
        pieces.len() > 1 && pieces.last() == Some(&"<blk>") && joint == Some(width),
        "Incompatible TDT vocabulary"
    );
    Ok(pieces)
}

/// Zipformer2 symbols from `symbol id` lines in id order, matching the joint
/// output. Trailing `#0`, `#1`... disambiguation tags are omitted.
pub fn zipformer_tokens(text: &[u8]) -> Result<Vec<&str>> {
    let mut symbols = Vec::new();
    for (i, line) in str::from_utf8(text)?.lines().enumerate() {
        let (symbol, id) = line
            .rsplit_once(' ')
            .context("Invalid Zipformer vocabulary")?;
        // The worker reply ends its text with NUL.
        ensure!(
            id.parse() == Ok(i) && !symbol.is_empty() && !symbol.contains(char::is_control),
            "Invalid Zipformer vocabulary"
        );
        match i.checked_sub(ZIPFORMER_SYMBOLS) {
            None => symbols.push(symbol),
            Some(tag) => ensure!(symbol == format!("#{tag}"), "Unexpected Zipformer symbol"),
        }
    }
    ensure!(
        symbols.len() == ZIPFORMER_SYMBOLS && symbols[..3] == ["<blk>", "<sos/eos>", "<unk>"],
        "Incompatible Zipformer vocabulary"
    );
    Ok(symbols)
}

/// Apply the same symbol and index checks before staging a voice and loading it.
pub fn symbols(tokenizer: &serde_json::Value) -> Result<std::collections::HashMap<char, i64>> {
    let vocab = tokenizer["model"]["vocab"]
        .as_object()
        .context("Missing Kokoro vocabulary")?
        .iter()
        .map(|(symbol, id)| {
            let mut chars = symbol.chars();
            match (chars.next(), chars.next(), id.as_i64()) {
                // Kokoro embeds 178 symbols.
                (Some(c), None, Some(id @ 0..178)) => Ok((c, id)),
                _ => bail!("Invalid Kokoro symbol {symbol:?}"),
            }
        })
        .collect::<Result<std::collections::HashMap<_, _>>>()?;
    ensure!(
        vocab.get(&'$') == Some(&0) && vocab.contains_key(&' '),
        "Incompatible Kokoro vocabulary"
    );
    Ok(vocab)
}

/// One Kokoro speaker: a row of 256 values for each count of 0 to 509 ids.
pub fn styles(data: &[u8]) -> Result<Vec<f32>> {
    let (values, _) = data.as_chunks::<4>();
    let styles: Vec<_> = values.iter().copied().map(f32::from_le_bytes).collect();
    ensure!(
        data.len() == 510 * 256 * 4 && styles.iter().all(|x| x.is_finite()),
        "Incompatible Kokoro voice"
    );
    Ok(styles)
}

fn fits(declared: &[Outlet], wanted: &[Io]) -> bool {
    let matches = |&(name, kind, dims): &Io| {
        declared.iter().any(|(n, k, shape)| {
            (n.as_str(), *k, shape.len()) == (name, kind, dims.len())
                && shape
                    .iter()
                    .zip(dims)
                    .all(|(&g, &e)| g == e || g == -1 || e == -1)
        })
    };
    wanted
        .iter()
        .all(|io| wanted.iter().any(|other| other.0 == io.0 && matches(other)))
}

/// Same names, order and types, and sizes as described at `zipformer`.
fn exact(declared: &[Outlet], wanted: &[Outlet]) -> bool {
    declared.len() == wanted.len()
        && declared.iter().zip(wanted).all(|(d, w)| {
            (&d.0, d.1, d.2.len()) == (&w.0, w.1, w.2.len())
                && d.2
                    .iter()
                    .zip(&w.2)
                    .all(|(&g, &e)| g == e.abs() || g == -1 && e < 0)
        })
}

#[derive(Clone, Copy)]
enum Value {
    Int(u64),
    Fixed,
    /// Starts at the current offset and ends at this one.
    Bytes(u64),
}

/// Name, element type and dimensions, with -1 for a symbolic size.
type Outlet = (String, u64, Vec<i64>);

/// One forward pass over a model.
struct Scan<'a, R> {
    source: BufReader<R>,
    at: u64,
    check: &'a dyn Fn() -> Result<()>,
    kokoro: bool,
    max_outlets: usize,
    integer_matmul: bool,
    signed_weights: bool,
    /// Found Kokoro's 178 symbols of 512 values. Kitten shares its interface
    /// but embeds narrower ones.
    symbols: bool,
    nodes: usize,
    /// Bytes of raw tensor data.
    weights: u64,
    inputs: Vec<Outlet>,
    outputs: Vec<Outlet>,
}

impl<'a, R: Read + Seek> Scan<'a, R> {
    fn model(mut source: R, role: &str, check: &'a dyn Fn() -> Result<()>) -> Result<Self> {
        let end = source.seek(SeekFrom::End(0))?;
        source.rewind()?;
        let mut source = BufReader::with_capacity(64 << 10, source);
        // ONNX Runtime would read these bytes as its own format instead.
        let mut head = [0; 8];
        source.read_exact(&mut head).context("Truncated ONNX")?;
        ensure!(&head[4..] != b"ORTM", "Unsupported ORT format");
        source.seek_relative(-8)?;
        let mut scan = Self {
            source,
            at: 0,
            check,
            kokoro: role == "kokoro",
            integer_matmul: false,
            signed_weights: false,
            // This encoder passes its state through 98 of them.
            max_outlets: if role == "zipformer_encoder" {
                99
            } else {
                MAX_OUTLETS
            },
            symbols: false,
            nodes: 0,
            weights: 0,
            inputs: Vec::new(),
            outputs: Vec::new(),
        };
        let mut found = false;
        scan.fields(
            end,
            [&[1, 2, 3, 4, 5, 6, 7], &[8, 14]],
            |scan, field| match field {
                (7, Bytes(end)) => {
                    found = true;
                    scan.graph(end, 0)
                }
                _ => Ok(()),
            },
        )?;
        ensure!(found, "Missing ONNX graph");
        Ok(scan)
    }

    /// Buffered bytes before `end`, at least one.
    fn fill(&mut self, end: u64) -> Result<&[u8]> {
        if self.source.buffer().is_empty() {
            (self.check)()?;
        }
        let data = self.source.fill_buf()?;
        let size = (end - self.at).min(data.len() as u64);
        ensure!(size > 0, "Truncated ONNX");
        Ok(&data[..size as usize])
    }

    fn skip(&mut self, to: u64) -> Result<()> {
        self.source.seek_relative((to - self.at) as i64)?;
        self.at = to;
        ensure!(
            to <= self.weights + MAX_STRUCTURE,
            "Oversized ONNX structure"
        );
        Ok(())
    }

    fn varint(&mut self, end: u64) -> Result<u64> {
        let mut value = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.fill(end)?[0];
            self.source.consume(1);
            self.at += 1;
            ensure!(shift < 63 || byte <= 1, "Overflow in ONNX integer");
            value |= u64::from(byte & 127) << shift;
            if byte < 128 {
                return Ok(value);
            }
        }
        bail!("Invalid ONNX integer")
    }

    /// Counts packed varints. Each ends at a byte below 128.
    fn count(&mut self, end: u64) -> Result<u64> {
        let mut count = 0;
        while self.at < end {
            let data = self.fill(end)?;
            count += data.iter().filter(|&&byte| byte < 128).count() as u64;
            let to = data.len() as u64 + self.at;
            self.skip(to)?;
        }
        Ok(count)
    }

    fn text(&mut self, end: u64) -> Result<String> {
        ensure!(end - self.at <= MAX_NAME, "Oversized ONNX name");
        let mut text = vec![0; (end - self.at) as usize];
        self.source.read_exact(&mut text)?;
        self.at = end;
        Ok(String::from_utf8(text)?)
    }

    /// Visits the fields of the message from the current offset to `end`. The
    /// first list may appear once, since protobuf would merge repeats, and the
    /// second any number of times. What `visit` leaves unread is skipped.
    fn fields(
        &mut self,
        end: u64,
        [once, many]: [&[u64]; 2],
        mut visit: impl FnMut(&mut Self, (u64, Value)) -> Result<()>,
    ) -> Result<()> {
        let mut seen = 0u32;
        while self.at < end {
            let key = self.varint(end)?;
            let field = key >> 3;
            if once.contains(&field) {
                ensure!(seen & (1 << field) == 0, "Repeated ONNX field {field}");
                seen |= 1 << field;
            } else {
                ensure!(many.contains(&field), "Unsupported ONNX field {field}");
            }
            let value = match key & 7 {
                0 => Int(self.varint(end)?),
                2 => {
                    let size = self.varint(end)?;
                    Bytes(self.at.saturating_add(size))
                }
                5 => Fixed,
                _ => bail!("Invalid ONNX field {field}"),
            };
            let next = match value {
                Int(_) => self.at,
                Fixed => self.at + 4,
                Bytes(next) => next,
            };
            ensure!(next <= end, "Truncated ONNX");
            visit(self, (field, value))?;
            self.skip(next)?;
        }
        Ok(())
    }

    fn graph(&mut self, end: u64, depth: usize) -> Result<()> {
        ensure!(depth <= MAX_DEPTH, "ONNX graph is too deep");
        self.fields(
            end,
            [&[2, 10], &[1, 5, 11, 12, 13, 14, 16]],
            |scan, field| {
                match field {
                    (1, Bytes(end)) => scan.node(end, depth)?,
                    (5, Bytes(end)) => scan.tensor(end)?,
                    (11 | 12, Bytes(end)) if depth == 0 => {
                        let outlet = scan.outlet(end)?;
                        let outlets = match field.0 {
                            11 => &mut scan.inputs,
                            _ => &mut scan.outputs,
                        };
                        ensure!(outlets.len() < scan.max_outlets, "Too many ONNX outlets");
                        ensure!(
                            !outlets.iter().any(|o| o.0 == outlet.0),
                            "Duplicate ONNX outlet"
                        );
                        outlets.push(outlet);
                    }
                    _ => {}
                }
                Ok(())
            },
        )
    }

    /// Reads a ValueInfoProto and the TypeProto.Tensor inside it.
    fn outlet(&mut self, end: u64) -> Result<Outlet> {
        let (mut name, mut kind, mut dims) = (String::new(), 0, Vec::new());
        self.fields(end, [&[1, 2, 3], &[4]], |scan, field| match field {
            (1, Bytes(end)) => {
                name = scan.text(end)?;
                Ok(())
            }
            (2, Bytes(end)) => scan.fields(end, [&[1, 6], &[]], |scan, field| match field {
                (1, Bytes(end)) => scan.fields(end, [&[1, 2], &[]], |scan, field| {
                    match field {
                        (1, Int(value)) => kind = value,
                        (2, Bytes(end)) => dims = scan.shape(end)?,
                        _ => {}
                    }
                    Ok(())
                }),
                _ => Ok(()),
            }),
            _ => Ok(()),
        })?;
        Ok((name, kind, dims))
    }

    fn shape(&mut self, end: u64) -> Result<Vec<i64>> {
        let mut dims = Vec::new();
        self.fields(end, [&[], &[1]], |scan, (_, dim)| {
            let mut size = -1;
            if let Bytes(end) = dim {
                scan.fields(end, [&[1, 2, 3], &[]], |_, field| {
                    if let (1, Int(value)) = field {
                        size = i64::try_from(value).context("Invalid ONNX dimension")?;
                    }
                    Ok(())
                })?;
            }
            dims.push(size);
            ensure!(dims.len() <= MAX_RANK, "Unsupported ONNX tensor rank");
            Ok(())
        })?;
        Ok(dims)
    }

    fn node(&mut self, end: u64, depth: usize) -> Result<()> {
        self.nodes += 1;
        ensure!(self.nodes <= MAX_NODES, "Too many ONNX nodes");
        let (mut op, mut domain) = (String::new(), String::new());
        self.fields(end, [&[3, 4, 6, 7], &[1, 2, 5, 9]], |scan, field| {
            match field {
                (4, Bytes(end)) => op = scan.text(end)?,
                (7, Bytes(end)) => domain = scan.text(end)?,
                (5, Bytes(end)) => scan.fields(
                    end,
                    [&[1, 2, 3, 4, 5, 6, 13, 20], &[7, 8, 9]],
                    |scan, field| match field {
                        (5, Bytes(end)) => scan.tensor(end),
                        (6, Bytes(end)) => scan.graph(end, depth + 1),
                        _ => Ok(()),
                    },
                )?,
                _ => {}
            }
            Ok(())
        })?;
        let has = |ops: &str| ops.split_whitespace().any(|name| name == op);
        self.integer_matmul |= op == "MatMulInteger";
        ensure!(
            match domain.as_str() {
                "" | "ai.onnx" => has(STANDARD) || self.kokoro && has(KOKORO),
                "com.microsoft" => has(MICROSOFT),
                _ => false,
            },
            "Unsupported ONNX operator {domain}:{op}"
        );
        Ok(())
    }

    /// Requires embedded storage of exactly the declared shape.
    fn tensor(&mut self, end: u64) -> Result<()> {
        let (mut kind, mut raw, mut dims) = (0, None, Vec::new());
        let (mut floats, mut ints, mut longs) = (0, 0, 0);
        self.fields(
            end,
            [&[2, 8, 9, 12, 14], &[1, 4, 5, 7, 16]],
            |scan, field| {
                match field {
                    (1, Int(dim)) => dims.push(dim),
                    (1, Bytes(end)) => {
                        while scan.at < end && dims.len() <= MAX_RANK {
                            dims.push(scan.varint(end)?);
                        }
                    }
                    (2, Int(value)) => kind = value,
                    (4, Fixed) => floats += 4,
                    (4, Bytes(end)) => floats += end - scan.at,
                    (5, Int(_)) => ints += 1,
                    (5, Bytes(end)) => ints += scan.count(end)?,
                    (7, Int(_)) => longs += 1,
                    (7, Bytes(end)) => longs += scan.count(end)?,
                    (9, Bytes(end)) => {
                        raw = Some(end - scan.at);
                        scan.weights += end - scan.at;
                    }
                    (14, Int(location)) => ensure!(location == 0, "External ONNX tensor"),
                    _ => {}
                }
                ensure!(dims.len() <= MAX_RANK, "Unsupported ONNX tensor rank");
                Ok(())
            },
        )?;
        self.symbols |= dims == [178, 512];
        self.signed_weights |= kind == 3 && dims.len() == 2;
        let elements = dims
            .iter()
            .try_fold(1u64, |n, &dim| {
                n.checked_mul(u32::try_from(dim).ok()?.into())
            })
            .context("Oversized ONNX tensor")?;
        // Float, int32, int64, bytes, bool, half and double.
        let width = match kind {
            F32 | I32 => 4,
            I64 | 11 => 8,
            2 | 3 | 9 => 1,
            10 => 2,
            _ => bail!("Unsupported ONNX tensor type {kind}"),
        };
        let typed = match (raw, kind) {
            (Some(_), _) => (0, 0, 0),
            (_, F32) => (elements.saturating_mul(4), 0, 0),
            (_, I64) => (0, 0, elements),
            _ => (0, elements, 0),
        };
        ensure!(
            (floats, ints, longs) == typed
                && raw.is_none_or(|raw| elements.checked_mul(width) == Some(raw)),
            "Invalid ONNX tensor storage"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn graph(data: &[u8], role: &str) -> Result<Option<i64>> {
        stream(Cursor::new(data), role, &|| Ok(()))
    }

    fn number(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while value > 127 {
            out.push(value as u8 | 128);
            value >>= 7;
        }
        out.push(value as u8);
        out
    }

    fn int(field: u64, value: u64) -> Vec<u8> {
        [number(field << 3), number(value)].concat()
    }

    fn bytes(field: u64, value: impl AsRef<[u8]>) -> Vec<u8> {
        let value = value.as_ref();
        [&number(field << 3 | 2), &number(value.len() as u64), value].concat()
    }

    fn declare(field: u64, name: &str, kind: u64, dims: &[i64]) -> Vec<u8> {
        let dims: Vec<_> = dims
            .iter()
            .flat_map(|&dim| bytes(1, if dim < 0 { vec![] } else { int(1, dim as u64) }))
            .collect();
        let tensor = [int(1, kind), bytes(2, dims)].concat();
        bytes(field, [bytes(1, name), bytes(2, bytes(1, tensor))].concat())
    }

    fn export(role: &str, body: &[u8]) -> Vec<u8> {
        shaped(role, body, "", &[])
    }

    fn shaped(role: &str, body: &[u8], name: &str, shape: &[i64]) -> Vec<u8> {
        let (_, inputs, outputs) = profile(role).unwrap();
        let mut graph = body.to_vec();
        for (field, list) in [(11, inputs), (12, outputs)] {
            let mut names = std::collections::HashSet::new();
            graph.extend(
                list.iter()
                    .filter(|io| names.insert(io.0))
                    .flat_map(|&(n, ty, dims)| {
                        declare(field, n, ty, if n == name { shape } else { dims })
                    }),
            );
        }
        [int(1, 8), bytes(7, graph)].concat()
    }

    fn node(domain: &str, op: &str, attributes: &[u8]) -> Vec<u8> {
        bytes(1, [&bytes(4, op), &bytes(7, domain), attributes].concat())
    }

    /// A Constant inside one branch of an `If`.
    fn nested(tensor: &[u8]) -> Vec<u8> {
        let constant = node("", "Constant", &bytes(5, bytes(5, tensor)));
        node("", "If", &bytes(5, bytes(6, constant)))
    }

    #[test]
    fn declared_shapes_must_accept_the_tensors_the_reader_supplies() {
        let accepts =
            |role, name, shape: &[i64]| graph(&shaped(role, &[], name, shape), role).is_ok();
        assert!(accepts("silero", "input", &[-1, -1]));
        assert!(accepts("silero", "input", &[1, 576]));
        assert!(!accepts("silero", "input", &[1, 512]));
        assert!(!accepts("silero", "stateN", &[2, 2, 128]));
        assert!(accepts("decoder", "targets", &[1, 1]));
        assert!(!accepts("decoder", "targets", &[1, 2]));
        assert!(!accepts("decoder", "encoder_outputs", &[1, 1024, 2]));
        assert!(!accepts("features", "waveforms", &[1, 16000]));

        let table = [
            int(1, 178),
            int(1, 512),
            int(2, 2),
            bytes(9, vec![0; 178 * 512]),
        ]
        .concat();
        let kokoro = |width| shaped("kokoro", &bytes(5, &table), "input_ids", &[1, width]);
        graph(&kokoro(-1), "kokoro").unwrap();
        assert!(graph(&kokoro(512), "kokoro").is_err());
    }

    /// Declares a layout as exported, with every size that may be symbolic so.
    fn layout(sides: &[Vec<Outlet>; 2]) -> Vec<u8> {
        with_matrix(sides, "MatMulInteger", 3)
    }

    fn with_matrix([inputs, outputs]: &[Vec<Outlet>; 2], op: &str, kind: u64) -> Vec<u8> {
        let side = |field, list: &[Outlet]| -> Vec<u8> {
            list.iter()
                .flat_map(|(name, kind, dims)| declare(field, name, *kind, dims))
                .collect()
        };
        let weights = [int(1, 1), int(1, 1), int(2, kind), bytes(9, [1])].concat();
        let graph = [
            node("", op, &[]),
            bytes(5, weights),
            side(11, inputs),
            side(12, outputs),
        ]
        .concat();
        [int(1, 8), bytes(7, graph)].concat()
    }

    #[test]
    fn a_zipformer_encoder_has_one_ordered_layout_per_context() {
        let role = "zipformer_encoder";
        let [long, short] = zipformer(role).try_into().unwrap();
        for sides in [&long, &short] {
            assert_eq!(sides.each_ref().map(Vec::len), [99, 99]);
            graph(&layout(sides), role).unwrap();
            assert!(graph(&with_matrix(sides, "MatMulInteger", 2), role).is_err());
            assert!(graph(&with_matrix(sides, "MatMul", 3), role).is_err());
        }
        // Spot checks against the export, whose other sizes are derived.
        let named = |name: &str| long.iter().flatten().find(|o| o.0 == name).unwrap();
        assert_eq!(long[0][43], *named("cached_key_7"));
        assert_eq!(named("cached_key_7").2, [16, -1, 256]);
        assert_eq!(named("cached_nonlin_attn_15").2, [1, -1, 64, 192]);
        assert_eq!(named("new_cached_val2_4").2, [-32, -1, 48]);
        assert_eq!(named("cached_conv1_3").2, [-1, 256, 15]);

        // Inferred lengths may be literal, but only with the right size.
        let refused = |edit: &dyn Fn(&mut [Vec<Outlet>; 2])| {
            let mut sides = long.clone();
            edit(&mut sides);
            graph(&layout(&sides), role).is_err()
        };
        assert!(!refused(&|s| s[1][1].2 = vec![128, 1, 128]));
        assert!(refused(&|s| s[1][1].2 = vec![64, 1, 128]));
        assert!(refused(&|s| s[1][0].2 = vec![-1, 16, 512]));
        // Contexts must agree, and state sizes must be known before a run.
        assert!(refused(&|s| s[0][1] = short[0][1].clone()));
        assert!(refused(&|s| s[0][1].2[0] = -1));
        assert!(refused(&|s| s[0][0].2[1] = -1));
        assert!(refused(&|s| s[0][5].2[0] = 2));
        assert!(refused(&|s| s[0][98].1 = I32));
        assert!(refused(&|s| s[0].swap(3, 4)));
        assert!(refused(&|s| s[1].swap(3, 4)));
        assert!(refused(&|s| drop(s[1].pop())));
        assert!(refused(&|s| s[1].push(("extra".into(), F32, vec![1]))));
        let other = [false, true].map(|output| zipformer_state(32, output));
        assert!(graph(&layout(&other), role).is_err());
    }

    #[test]
    fn zipformer_graphs_share_their_widths() {
        for (role, field, index) in [
            ("zipformer_decoder", 0, 0),
            ("zipformer_decoder", 1, 0),
            ("zipformer_joiner", 0, 0),
            ("zipformer_joiner", 0, 1),
            ("zipformer_joiner", 1, 0),
        ] {
            let mut sides = zipformer(role).remove(0);
            graph(&layout(&sides), role).unwrap();
            let width = sides[field][index].2[1];
            for other in [-1, width - 1] {
                sides[field][index].2[1] = other;
                assert!(graph(&layout(&sides), role).is_err());
            }
        }
    }

    #[test]
    fn other_readers_keep_their_outlet_limit() {
        let extra = |count| -> Vec<u8> {
            (0..count)
                .flat_map(|i| declare(12, &format!("extra{i}"), F32, &[]))
                .collect()
        };
        // Silero declares two outputs itself.
        graph(&export("silero", &extra(MAX_OUTLETS - 2)), "silero").unwrap();
        assert!(graph(&export("silero", &extra(MAX_OUTLETS - 1)), "silero").is_err());
    }

    #[test]
    fn only_embedded_tensors_and_known_operators_are_accepted() {
        let tensor = [int(1, 2), int(2, F32), bytes(9, [0; 8])].concat();
        let valid = export("silero", &nested(&tensor));
        graph(&valid, "silero").unwrap();
        assert!(graph(&valid, "decoder").is_err());
        assert!((0..valid.len()).all(|end| graph(&valid[..end], "silero").is_err()));

        let mut deep = node("", "Relu", &[]);
        for _ in 0..=MAX_DEPTH {
            deep = node("", "If", &bytes(5, bytes(6, deep)));
        }
        for body in [
            // External, misplaced, mixed and oversized storage.
            nested(&[&tensor[..], &int(14, 1)].concat()),
            nested(&[&tensor[..], &bytes(13, [])].concat()),
            nested(&[&tensor[..], &int(1, 2)].concat()),
            nested(&[&tensor[..], &bytes(4, [0; 8])].concat()),
            nested(&[&int(1, 1 << 31).repeat(2), &tensor[..]].concat()),
            bytes(15, []),
            node("custom", "Relu", &[]),
            node("com.microsoft", "EPContext", &[]),
            node("", "Loop", &[]),
            node("", "Relu", &bytes(4, "Loop")),
            node("", "Relu", &[]).repeat(MAX_NODES + 1),
            node("", "Relu", &bytes(7, vec![b'a'; 1025])),
            declare(12, "extra", F32, &[]).repeat(MAX_OUTLETS),
            declare(12, "extra", F32, &[1; MAX_RANK + 1]),
            bytes(10, vec![0; MAX_STRUCTURE as usize]),
            deep,
        ] {
            assert!(graph(&export("silero", &body), "silero").is_err());
        }
        let looped = node("", "Loop", &[]);
        assert!(graph(&export("kokoro", &looped), "kokoro").is_err());
        let symbols = [
            int(1, 178),
            int(1, 512),
            int(2, 2),
            bytes(9, [0; 178 * 512]),
        ]
        .concat();
        let kokoro = export("kokoro", &[looped, bytes(5, symbols)].concat());
        graph(&kokoro, "kokoro").unwrap();

        // A second graph, a local function and an ORT file inside a valid one.
        for extra in [&valid[2..], &bytes(25, [])] {
            assert!(graph(&[&valid, extra].concat(), "silero").is_err());
        }
        let ort = [bytes(2, "xxORTM"), valid].concat();
        assert!(graph(&ort, "silero").is_err());
    }

    /// Counts the bytes that reach the reader.
    struct Counted(Cursor<Vec<u8>>, usize);

    impl Read for Counted {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let size = self.0.read(out)?;
            self.1 += size;
            Ok(size)
        }
    }

    impl Seek for Counted {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.0.seek(to)
        }
    }

    #[test]
    fn a_file_is_checked_without_reading_its_tensors() {
        let size = MAX_STRUCTURE + 4;
        let tensor = [
            int(1, size / 4),
            int(2, F32),
            bytes(9, vec![0; size as usize]),
        ]
        .concat();
        let valid = export("encoder", &bytes(5, tensor));
        let mut file = Counted(Cursor::new(valid), 0);
        stream(&mut file, "encoder", &|| Ok(())).unwrap();
        assert!(file.0.position() == 0 && file.1 < 1 << 20);

        // Structure is read, so it stops at a cancelled check.
        let packed = [int(1, 1 << 20), int(2, I64), bytes(7, vec![0; 1 << 20])].concat();
        let mut file = Counted(Cursor::new(export("encoder", &bytes(5, packed))), 0);
        let checks = std::cell::Cell::new(0);
        let check = || {
            checks.set(checks.get() + 1);
            ensure!(checks.get() < 3, "Cancelled");
            Ok(())
        };
        let error = stream(&mut file, "encoder", &check).unwrap_err();
        assert!(error.to_string() == "Cancelled" && file.1 < 1 << 20);
    }

    #[test]
    fn a_vocabulary_matches_the_joint_and_ends_with_the_blank() {
        // Neither the encoder nor a decoder with an undeclared joint width can pair the vocabulary.
        assert!(
            vocabulary(
                graph(&export("decoder", &[]), "decoder").unwrap(),
                b"a 0\n<blk> 1"
            )
            .is_err()
        );
        let text = "<unk> 0\n\u{2581}a 1\n<blk> 2\n";
        assert_eq!(
            vocabulary(Some(8), text.as_bytes()).unwrap(),
            ["<unk>", "\u{2581}a", "<blk>"]
        );
        assert!(vocabulary(Some(9), text.as_bytes()).is_err());
        for text in ["<unk> 0\n<blk> 1\na 2", "a 1\nb 0\n<blk> 2", "a b c", ""] {
            assert!(vocabulary(Some(8), text.as_bytes()).is_err());
        }
    }

    #[test]
    fn zipformer_symbols_are_ordered_and_exclude_disambiguation_tags() {
        let mut lines: Vec<_> = (0..502).map(|i| format!("\u{2581}s{i} {i}")).collect();
        for (i, line) in ["<blk> 0", "<sos/eos> 1", "<unk> 2"].iter().enumerate() {
            lines[i] = line.to_string();
        }
        lines[500] = "#0 500".into();
        lines[501] = "#1 501".into();
        let text = lines.join("\n");
        let symbols = zipformer_tokens(text.as_bytes()).unwrap();
        assert_eq!((symbols.len(), symbols[499]), (500, "\u{2581}s499"));
        assert!(zipformer_tokens(lines[..499].join("\n").as_bytes()).is_err());
        for (i, line) in [
            (0, "<blank> 0"),
            (2, "<unk> 3"),
            (7, " 7"),
            (7, "a\0b 7"),
            (500, "extra 500"),
            (501, "#2 501"),
        ] {
            let mut lines = lines.clone();
            lines[i] = line.into();
            assert!(
                zipformer_tokens(lines.join("\n").as_bytes()).is_err(),
                "{line:?}"
            );
        }
    }

    #[test]
    fn kokoro_ids_must_fit_the_embedding() {
        let tokenizer = |last| serde_json::json!({"model":{"vocab":{"$":0," ":16,"z":last}}});
        assert!(symbols(&tokenizer(177)).is_ok());
        assert!(symbols(&tokenizer(178)).is_err());
        assert!(symbols(&tokenizer(-1)).is_err());
    }

    #[test]
    fn a_voice_has_every_finite_row() {
        let mut voice = vec![0; 510 * 256 * 4];
        assert_eq!(styles(&voice).unwrap().len(), 510 * 256);
        assert!(styles(&voice[1024..]).is_err());
        voice[..4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(styles(&voice).is_err());
    }
}
