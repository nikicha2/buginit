use std::collections::HashMap;

use crate::config::ServiceConfig;

use super::{RelationshipType, StartupGraphError, StartupNode};

#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct StartupGraph {
    pub nodes: Vec<StartupNode>,
    pub ordering: Vec<Vec<usize>>,
}

#[allow(dead_code)]
impl StartupGraph {
    pub(crate) fn new(services: &[ServiceConfig]) -> Result<Self, StartupGraphError> {
        let mut lookup = HashMap::with_capacity(services.len());

        for (index, service) in services.iter().enumerate() {
            if lookup.insert(service.name.clone(), index).is_some() {
                return Err(StartupGraphError::DuplicateServiceName(
                    service.name.clone(),
                ));
            }
        }

        let nodes = services.iter().map(StartupNode::from).collect::<Vec<_>>();
        let mut ordering = vec![Vec::new(); nodes.len()];

        for (source_index, service) in services.iter().enumerate() {
            validate_references(
                service,
                RelationshipType::Requires,
                &service.startup.requires,
                &lookup,
            )?;
            validate_references(
                service,
                RelationshipType::Wants,
                &service.startup.wants,
                &lookup,
            )?;

            for reference in &service.startup.after {
                let target_index =
                    resolve_reference(service, RelationshipType::After, reference, &lookup)?;
                add_edge(&mut ordering, target_index, source_index);
            }

            for reference in &service.startup.before {
                let target_index =
                    resolve_reference(service, RelationshipType::Before, reference, &lookup)?;
                add_edge(&mut ordering, source_index, target_index);
            }
        }

        Ok(Self { nodes, ordering })
    }
}

#[allow(dead_code)]
fn validate_references(
    service: &ServiceConfig,
    relationship: RelationshipType,
    references: &[String],
    lookup: &HashMap<String, usize>,
) -> Result<(), StartupGraphError> {
    for reference in references {
        resolve_reference(service, relationship, reference, lookup)?;
    }

    Ok(())
}

#[allow(dead_code)]
fn resolve_reference(
    service: &ServiceConfig,
    relationship: RelationshipType,
    reference: &str,
    lookup: &HashMap<String, usize>,
) -> Result<usize, StartupGraphError> {
    lookup
        .get(reference)
        .copied()
        .ok_or_else(|| StartupGraphError::MissingReference {
            service: service.name.clone(),
            relationship,
            reference: reference.to_string(),
        })
}

#[allow(dead_code)]
fn add_edge(ordering: &mut [Vec<usize>], source: usize, target: usize) {
    if !ordering[source].contains(&target) {
        ordering[source].push(target);
    }
}

impl TryFrom<&[ServiceConfig]> for StartupGraph {
    type Error = StartupGraphError;

    fn try_from(services: &[ServiceConfig]) -> Result<Self, Self::Error> {
        Self::new(services)
    }
}

#[cfg(test)]
mod tests {
    use crate::config::{ExecutionConfig, ServiceType, StartupConfig, SupervisionConfig};

    use super::*;

    fn service(name: &str, startup: StartupConfig) -> ServiceConfig {
        ServiceConfig {
            name: name.to_string(),
            execution: ExecutionConfig {
                program: "/bin/true".to_string(),
                args: vec![],
                working_directory: None,
                environment: vec![],
                environment_file: vec![],
            },
            startup,
            supervision: SupervisionConfig {
                service_type: ServiceType::Simple,
                restart: None,
                restart_delay: None,
                restart_limit: None,
                on_failure: vec![],
            },
        }
    }

    fn startup(
        requires: &[&str],
        wants: &[&str],
        after: &[&str],
        before: &[&str],
    ) -> StartupConfig {
        StartupConfig {
            requires: requires.iter().map(|name| (*name).to_string()).collect(),
            wants: wants.iter().map(|name| (*name).to_string()).collect(),
            after: after.iter().map(|name| (*name).to_string()).collect(),
            before: before.iter().map(|name| (*name).to_string()).collect(),
        }
    }

    #[test]
    fn creates_empty_graph() {
        let graph = StartupGraph {
            nodes: vec![],
            ordering: vec![],
        };

        assert!(graph.nodes.is_empty());
        assert!(graph.ordering.is_empty());
    }

    #[test]
    fn stores_multiple_nodes() {
        let graph = StartupGraph {
            nodes: vec![
                StartupNode {
                    name: "database".to_string(),
                    config: StartupConfig::default(),
                },
                StartupNode {
                    name: "api".to_string(),
                    config: StartupConfig::default(),
                },
            ],
            ordering: vec![vec![], vec![]],
        };

        assert_eq!(graph.nodes.len(), 2);
        assert_eq!(graph.nodes[0].name, "database");
        assert_eq!(graph.nodes[1].name, "api");
        assert_eq!(graph.ordering.len(), graph.nodes.len());
    }

    #[test]
    fn each_node_has_a_corresponding_adjacency_list() {
        let graph = StartupGraph {
            nodes: vec![
                StartupNode {
                    name: "database".to_string(),
                    config: StartupConfig::default(),
                },
                StartupNode {
                    name: "api".to_string(),
                    config: StartupConfig::default(),
                },
                StartupNode {
                    name: "worker".to_string(),
                    config: StartupConfig::default(),
                },
            ],
            ordering: vec![vec![], vec![], vec![]],
        };

        assert_eq!(graph.ordering.len(), 3);
        for adjacency in &graph.ordering {
            assert!(adjacency.is_empty());
        }
    }

    #[test]
    fn stores_multiple_outgoing_edges_in_adjacency_list() {
        let graph = StartupGraph {
            nodes: vec![
                StartupNode {
                    name: "database".to_string(),
                    config: StartupConfig::default(),
                },
                StartupNode {
                    name: "api".to_string(),
                    config: StartupConfig::default(),
                },
                StartupNode {
                    name: "worker".to_string(),
                    config: StartupConfig::default(),
                },
            ],
            ordering: vec![vec![1, 2], vec![], vec![]],
        };

        assert_eq!(graph.ordering[0], vec![1, 2]);
    }

    #[test]
    fn constructs_nodes_and_preserves_startup_configuration() {
        let services = vec![
            service("database", startup(&[], &[], &[], &[])),
            service(
                "api",
                startup(&["database"], &["network"], &[], &["metrics"]),
            ),
            service("network", startup(&[], &[], &[], &[])),
            service("metrics", startup(&[], &[], &[], &[])),
        ];

        let graph = StartupGraph::new(&services).unwrap();

        assert_eq!(graph.nodes.len(), 4);
        assert_eq!(graph.nodes[0].name, "database");
        assert_eq!(graph.nodes[1].config.requires, vec!["database"]);
        assert_eq!(graph.nodes[1].config.wants, vec!["network"]);
        assert_eq!(graph.nodes[1].config.before, vec!["metrics"]);
        assert_eq!(graph.ordering.len(), 4);
    }

    #[test]
    fn accepts_valid_requires_wants_after_and_before_references() {
        let services = vec![
            service("database", startup(&[], &[], &[], &[])),
            service("network", startup(&[], &[], &[], &[])),
            service(
                "api",
                startup(&["database"], &["network"], &["database"], &["network"]),
            ),
        ];

        assert!(StartupGraph::new(&services).is_ok());
    }

    #[test]
    fn rejects_duplicate_service_names() {
        let services = vec![
            service("api", startup(&[], &[], &[], &[])),
            service("api", startup(&[], &[], &[], &[])),
        ];

        assert_eq!(
            StartupGraph::new(&services).unwrap_err(),
            StartupGraphError::DuplicateServiceName("api".to_string())
        );
    }

    #[test]
    fn rejects_missing_requires_reference() {
        let services = vec![service("api", startup(&["missing"], &[], &[], &[]))];

        assert_missing_reference(&services, "api", RelationshipType::Requires, "missing");
    }

    #[test]
    fn rejects_missing_wants_reference() {
        let services = vec![service("api", startup(&[], &["missing"], &[], &[]))];

        assert_missing_reference(&services, "api", RelationshipType::Wants, "missing");
    }

    #[test]
    fn rejects_missing_after_reference() {
        let services = vec![service("api", startup(&[], &[], &["missing"], &[]))];

        assert_missing_reference(&services, "api", RelationshipType::After, "missing");
    }

    #[test]
    fn rejects_missing_before_reference() {
        let services = vec![service("api", startup(&[], &[], &[], &["missing"]))];

        assert_missing_reference(&services, "api", RelationshipType::Before, "missing");
    }

    #[test]
    fn after_creates_edge_from_referenced_service_to_source() {
        let services = vec![
            service("database", startup(&[], &[], &[], &[])),
            service("api", startup(&[], &[], &["database"], &[])),
        ];

        let graph = StartupGraph::new(&services).unwrap();

        assert_eq!(graph.ordering[0], vec![1]);
        assert!(graph.ordering[1].is_empty());
    }

    #[test]
    fn before_creates_edge_from_source_to_referenced_service() {
        let services = vec![
            service("api", startup(&[], &[], &[], &["database"])),
            service("database", startup(&[], &[], &[], &[])),
        ];

        let graph = StartupGraph::new(&services).unwrap();

        assert_eq!(graph.ordering[0], vec![1]);
        assert!(graph.ordering[1].is_empty());
    }

    #[test]
    fn multiple_ordering_relationships_create_correct_adjacency_lists() {
        let services = vec![
            service("c", startup(&[], &[], &[], &["b"])),
            service("b", startup(&[], &[], &[], &["a"])),
            service("a", startup(&[], &[], &[], &[])),
        ];

        let graph = StartupGraph::new(&services).unwrap();

        assert_eq!(graph.ordering[0], vec![1]);
        assert_eq!(graph.ordering[1], vec![2]);
        assert!(graph.ordering[2].is_empty());
    }

    #[test]
    fn redundant_after_and_before_declaration_creates_one_edge() {
        let services = vec![
            service("a", startup(&[], &[], &[], &["b"])),
            service("b", startup(&[], &[], &["a"], &[])),
        ];

        let graph = StartupGraph::new(&services).unwrap();

        assert_eq!(graph.ordering[0], vec![1]);
        assert!(graph.ordering[1].is_empty());
    }

    #[test]
    fn requires_and_wants_do_not_create_ordering_edges() {
        let services = vec![
            service("dependency", startup(&[], &[], &[], &[])),
            service("api", startup(&["dependency"], &["dependency"], &[], &[])),
        ];

        let graph = StartupGraph::new(&services).unwrap();

        assert!(graph.ordering[0].is_empty());
        assert!(graph.ordering[1].is_empty());
    }

    fn assert_missing_reference(
        services: &[ServiceConfig],
        service_name: &str,
        relationship: RelationshipType,
        reference: &str,
    ) {
        assert_eq!(
            StartupGraph::new(services).unwrap_err(),
            StartupGraphError::MissingReference {
                service: service_name.to_string(),
                relationship,
                reference: reference.to_string(),
            }
        );
    }
}
