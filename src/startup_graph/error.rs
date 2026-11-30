use std::{error::Error, fmt};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum RelationshipType {
    Requires,
    Wants,
    After,
    Before,
}

impl fmt::Display for RelationshipType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Requires => formatter.write_str("Requires"),
            Self::Wants => formatter.write_str("Wants"),
            Self::After => formatter.write_str("After"),
            Self::Before => formatter.write_str("Before"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum StartupGraphError {
    DuplicateServiceName(String),
    OrderingCycle(Vec<String>),
    MissingReference {
        service: String,
        relationship: RelationshipType,
        reference: String,
    },
}

impl fmt::Display for StartupGraphError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateServiceName(name) => {
                write!(formatter, "duplicate service name: {name}")
            }
            Self::OrderingCycle(services) => {
                write!(
                    formatter,
                    "ordering cycle detected among services: {:?}",
                    services
                )
            }
            Self::MissingReference {
                service,
                relationship,
                reference,
            } => write!(
                formatter,
                "service '{service}' contains a missing {relationship} reference to '{reference}'"
            ),
        }
    }
}

impl Error for StartupGraphError {}
