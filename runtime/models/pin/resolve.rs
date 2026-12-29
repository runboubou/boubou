//! Setup accepts a complete pin. Content and local readiness checks use its stored ID.
use super::{Incompatible, Model, Record, Unsupported, alias, valid_id};
use crate::{
    Runtime,
    models::catalog::{Selection, SelectionError},
};

fn builtin(operation: &str, name: &str, backend: Option<&str>) -> Result<Model, Unsupported> {
    if name.contains(['@', '/', '\\']) || name.starts_with("bb1.") || name.starts_with("bd1.") {
        return Err(Unsupported::Invalid);
    }
    Model::resolve(operation, alias(name), backend)
}

/// A valid pin can name a reader that only another build has.
fn refused(error: anyhow::Error, other: Unsupported) -> Unsupported {
    if error.is::<Incompatible>() {
        Unsupported::Model
    } else {
        other
    }
}

fn pinned(operation: &str, record: Record, backend: Option<&str>) -> Result<Model, Unsupported> {
    let manifest = record.manifest().map_err(|_| Unsupported::Invalid)?;
    let profile = manifest.profile().map_err(|_| Unsupported::Model)?;
    if profile.operation != operation {
        return Err(Unsupported::Model);
    }
    manifest.bind(&record, backend)
}

impl Model {
    /// Resolve one built-in name or full pin without consulting the host cache.
    pub fn resolve_pin(
        operation: &str,
        name: &str,
        backend: Option<&str>,
    ) -> Result<Self, Unsupported> {
        if name.starts_with("bb1.") {
            let record = Record::from_pin(name).map_err(|e| refused(e, Unsupported::Invalid))?;
            pinned(operation, record, backend)
        } else {
            builtin(operation, name, backend)
        }
    }
}

impl Selection {
    pub fn resolve_pins<S: AsRef<str>>(
        fields: impl IntoIterator<Item = (S, S)>,
    ) -> Result<Self, SelectionError> {
        Self::resolve_with(fields, Model::resolve_pin)
    }
}

impl Runtime {
    /// A stored ID is usable only when the local record verifies against that ID.
    pub fn resolve_id(
        &self,
        operation: &str,
        name: &str,
        backend: Option<&str>,
    ) -> Result<Model, Unsupported> {
        if !name.starts_with("bd1.") {
            return builtin(operation, name, backend);
        }
        if !valid_id(name) {
            return Err(Unsupported::Invalid);
        }
        let record = self
            .record(name)
            .map_err(|e| refused(e, Unsupported::Missing))?;
        pinned(operation, record, backend)
    }

    pub fn resolve_ids<S: AsRef<str>>(
        &self,
        fields: impl IntoIterator<Item = (S, S)>,
    ) -> Result<Selection, SelectionError> {
        Selection::resolve_with(fields, |operation, name, backend| {
            self.resolve_id(operation, name, backend)
        })
    }
}
