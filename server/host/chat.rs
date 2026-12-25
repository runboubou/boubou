//! Bind one private process to the public service.
use crate::http::{Api, Profile};
use anyhow::Result;
pub use boubou_runtime::workers::unix::{Server, Session};

pub fn api(
    server: &Server,
    voices: Option<String>,
    profile: Profile,
    replaceable: bool,
) -> Result<Api> {
    let worker = server.endpoint()?;
    Ok(Api {
        address: worker.address,
        reservation: worker.reservation,
        runner_key: worker.key,
        voices,
        share: None,
        profile,
        confirms_idle: true,
        stuck: replaceable.then_some(worker.stuck),
    })
}
