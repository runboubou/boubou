//! Verify the operator's staged models without writing files or acquiring workers.
use super::*;
use boubou_runtime::{Cancelled, InferenceError};

impl Request<'_, '_> {
    pub(super) fn check(
        &self,
        client: &mut impl Stream,
        models: &[Model],
        realtime: bool,
    ) -> Result<()> {
        for model in models {
            let visitor = RefCell::new(&mut *client);
            let verified = self.desk.runtime.verify(model, &|| {
                self.waiting(&mut *visitor.borrow_mut(), &self.desk.closing)
            });
            let Err(error) = verified else { continue };
            if error.is::<Cancelled>() {
                return self.stopped(client, error);
            }
            let field = if realtime {
                prepare::stage(model)
            } else {
                "model"
            };
            let missing = matches!(error.downcast_ref(), Some(InferenceError::MissingFiles));
            let (status, mut cause) = self.problem(&error.context(model.clone()));
            cause["param"] = field.into();
            if missing {
                // Only catalog values may appear as command arguments.
                let message = if pin::valid_id(model.id()) {
                    "Run `boubou pull @file` on the server with the original record and the requested options, then check again.".to_owned()
                } else {
                    let mut command =
                        format!("boubou pull {} --backend {}", model.id(), model.backend());
                    if let Model::Speech(binding) = model {
                        command += &format!(" --voice \"{}\"", binding.voice());
                    }
                    format!("Run `{command}` on the server, then check again.")
                };
                cause["message"] = message.into();
            }
            return self.send(client, status, json!({"error": cause}));
        }
        self.send(client, "200 OK", json!({"status": "ready"}))
    }
}
