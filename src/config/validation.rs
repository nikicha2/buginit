use std::{collections::HashSet, error::Error, fmt};

use crate::config::ServiceConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DuplicateServiceNameError {
    pub duplicate_name: String,
}

impl fmt::Display for DuplicateServiceNameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "duplicate service name: {}", self.duplicate_name)
    }
}

impl Error for DuplicateServiceNameError {}

pub(crate) fn validate_unique_names(
    services: &[ServiceConfig],
) -> Result<(), DuplicateServiceNameError> {
    let mut names = HashSet::new();

    for service in services {
        if !names.insert(service.name.as_str()) {
            return Err(DuplicateServiceNameError {
                duplicate_name: service.name.clone(),
            });
        }
    }

    Ok(())
}
