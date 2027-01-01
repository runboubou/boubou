use anyhow::{Result, ensure};
use ort::{
    session::Session,
    value::{Outlet, TensorElementType},
};

pub(super) fn cpu(bytes: &[u8], prepack: bool, pinned_kokoro: bool) -> ort::Result<Session> {
    #[cfg(test)]
    crate::loader::init_for_tests();
    // One thread makes some quantized Kokoro exports return non-finite audio.
    let least = if pinned_kokoro { 2 } else { 1 };
    let threads = crate::worker::available_threads().clamp(least, 4);
    let mut builder = Session::builder()?
        .with_intra_threads(threads)?
        .with_inter_threads(1)?;
    if !prepack {
        builder = builder.with_prepacking(false)?;
    }
    // Explicit layout optimization works for mixed-precision Kokoro on
    // Linux. ORT 1.24.2's default can fail before the first job, while
    // disabling layout optimization changes the output of UINT8 models.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if pinned_kokoro {
        use ort::session::builder::GraphOptimizationLevel;
        builder = builder.with_optimization_level(GraphOptimizationLevel::Level3)?;
    }
    builder.commit_from_memory(bytes)
}
/// Required inputs, then the outputs read. -1 accepts a dynamic dimension. A
/// repeated output lists alternative shapes.
pub(crate) type Io = (&'static str, TensorElementType, &'static [i64]);
pub(crate) fn graph(name: &str, bytes: &[u8], io: [&[Io]; 2]) -> Result<Session> {
    graph_with_prepacking(name, bytes, io, true)
}

pub(crate) fn graph_with_prepacking(
    name: &str,
    bytes: &[u8],
    [inputs, outputs]: [&[Io]; 2],
    prepack: bool,
) -> Result<Session> {
    let session = cpu(
        bytes,
        prepack,
        name == "StyleTTS" && crate::worker::pinned(),
    )?;
    let fits = |outlets: &[Outlet], &(io, ty, dims): &Io| {
        outlets.iter().any(|o| {
            o.name() == io
                && o.dtype().tensor_type() == Some(ty)
                && o.dtype().tensor_shape().is_some_and(|shape| {
                    shape.len() == dims.len()
                        && shape
                            .iter()
                            .zip(dims)
                            .all(|(&g, &e)| g == e || g < 0 || e < 0)
                })
        })
    };
    ensure!(
        session.inputs().len() == inputs.len()
            && inputs.iter().all(|io| fits(session.inputs(), io))
            && outputs.iter().all(|&(name, ..)| {
                outputs
                    .iter()
                    .any(|io| io.0 == name && fits(session.outputs(), io))
            }),
        "Incompatible ONNX {name}"
    );
    Ok(session)
}
