use anyhow::{Result, ensure};
use ort::{
    session::Session,
    value::{Outlet, TensorElementType},
};

pub fn cpu(bytes: &[u8]) -> ort::Result<Session> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
    let mut builder = Session::builder()?
        .with_intra_threads(threads)?
        .with_inter_threads(1)?;
    builder.commit_from_memory(bytes)
}
/// Required inputs, then the outputs read. -1 accepts a dynamic dimension.
pub(crate) type Io = (&'static str, TensorElementType, &'static [i64]);
pub(crate) fn graph(name: &str, bytes: &[u8], [inputs, outputs]: [&[Io]; 2]) -> Result<Session> {
    let session = cpu(bytes)?;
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
