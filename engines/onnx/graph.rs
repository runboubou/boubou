use anyhow::{Result, ensure};
use ort::{
    session::Session,
    value::{Outlet, TensorElementType},
};

fn cpu(bytes: &[u8], prepack: bool) -> ort::Result<Session> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
    let mut builder = Session::builder()?
        .with_intra_threads(threads)?
        .with_inter_threads(1)?;
    if !prepack {
        builder = builder.with_prepacking(false)?;
    }
    builder.commit_from_memory(bytes)
}
/// Required inputs, then the outputs read. -1 accepts a dynamic dimension.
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
    let session = cpu(bytes, prepack)?;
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
            && outputs.iter().all(|io| fits(session.outputs(), io)),
        "Incompatible ONNX {name}"
    );
    Ok(session)
}
