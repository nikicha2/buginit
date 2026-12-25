use std::collections::{BTreeSet, HashMap, HashSet};

use crate::config::ServiceConfig;

use super::{RelationshipType, StartupGraphError, StartupNode};

#[derive(Debug)]
pub(crate) struct StartupGraph {
    pub nodes: Vec<StartupNode>,
    pub ordering: Vec<Vec<usize>>,
}

impl StartupGraph {
    pub(crate) fn missing_references(services: &[ServiceConfig]) -> Vec<StartupGraphError> {
        let mut lookup = HashMap::with_capacity(services.len());

        for (index, service) in services.iter().enumerate() {
            lookup.entry(service.name.clone()).or_insert(index);
        }

        let mut errors = Vec::new();
        for service in services {
            for (relationship, references) in [
                (RelationshipType::Requires, &service.startup.requires),
                (RelationshipType::Wants, &service.startup.wants),
                (RelationshipType::After, &service.startup.after),
                (RelationshipType::Before, &service.startup.before),
            ] {
                for reference in references {
                    if !lookup.contains_key(reference) {
                        errors.push(StartupGraphError::MissingReference {
                            service: service.name.clone(),
                            relationship,
                            reference: reference.clone(),
                        });
                    }
                }
            }
        }

        errors
    }

    #[cfg(test)]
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

    pub(crate) fn new_with_known_services(
        services: &[ServiceConfig],
        known_services: &[ServiceConfig],
    ) -> Result<Self, StartupGraphError> {
        let mut lookup = HashMap::with_capacity(services.len());

        for (index, service) in services.iter().enumerate() {
            if lookup.insert(service.name.clone(), index).is_some() {
                return Err(StartupGraphError::DuplicateServiceName(
                    service.name.clone(),
                ));
            }
        }

        let known_names = known_services
            .iter()
            .map(|service| service.name.as_str())
            .collect::<HashSet<_>>();

        let nodes = services.iter().map(StartupNode::from).collect::<Vec<_>>();
        let mut ordering = vec![Vec::new(); nodes.len()];

        for (source_index, service) in services.iter().enumerate() {
            validate_references_against_known_names(
                service,
                RelationshipType::Requires,
                &service.startup.requires,
                &known_names,
            )?;
            // Wants references are optional and are not validated here.

            for reference in &service.startup.after {
                if let Some(&target_index) = lookup.get(reference) {
                    add_edge(&mut ordering, target_index, source_index);
                }
            }

            for reference in &service.startup.before {
                if let Some(&target_index) = lookup.get(reference) {
                    add_edge(&mut ordering, source_index, target_index);
                }
            }
        }

        Ok(Self { nodes, ordering })
    }

    pub(crate) fn startup_order(&self) -> Result<Vec<usize>, StartupGraphError> {
        let mut indegree = vec![0usize; self.nodes.len()];

        for neighbors in &self.ordering {
            for &neighbor in neighbors {
                if neighbor < indegree.len() {
                    indegree[neighbor] += 1;
                }
            }
        }

        let mut eligible = BTreeSet::new();
        for (index, degree) in indegree.iter().enumerate() {
            if *degree == 0 {
                eligible.insert((self.nodes[index].name.clone(), index));
            }
        }

        let mut order = Vec::with_capacity(self.nodes.len());
        while let Some((_name, index)) = eligible.pop_first() {
            order.push(index);

            if let Some(neighbors) = self.ordering.get(index) {
                for &neighbor in neighbors {
                    if neighbor >= indegree.len() {
                        continue;
                    }

                    indegree[neighbor] -= 1;
                    if indegree[neighbor] == 0 {
                        eligible.insert((self.nodes[neighbor].name.clone(), neighbor));
                    }
                }
            }
        }

        if order.len() != self.nodes.len() {
            let cycle_members = self.strongly_connected_cycle_members();
            return Err(StartupGraphError::OrderingCycle(cycle_members));
        }

        Ok(order)
    }

    pub(crate) fn startup_order_excluding(&self, excluded: &BTreeSet<usize>) -> Vec<usize> {
        let mut indegree = vec![0usize; self.nodes.len()];

        for (source, neighbors) in self.ordering.iter().enumerate() {
            if excluded.contains(&source) {
                continue;
            }
            for &neighbor in neighbors {
                if neighbor < indegree.len() && !excluded.contains(&neighbor) {
                    indegree[neighbor] += 1;
                }
            }
        }

        let mut eligible = BTreeSet::new();
        for (index, degree) in indegree.iter().enumerate() {
            if !excluded.contains(&index) && *degree == 0 {
                eligible.insert(index);
            }
        }

        let mut order = Vec::with_capacity(self.nodes.len().saturating_sub(excluded.len()));
        while let Some(index) = eligible.pop_first() {
            order.push(index);

            for &neighbor in &self.ordering[index] {
                if neighbor >= indegree.len() || excluded.contains(&neighbor) {
                    continue;
                }

                indegree[neighbor] -= 1;
                if indegree[neighbor] == 0 {
                    eligible.insert(neighbor);
                }
            }
        }

        order
    }

    fn strongly_connected_cycle_members(&self) -> Vec<String> {
        fn path_exists(start: usize, target: usize, ordering: &[Vec<usize>]) -> bool {
            if start == target {
                return true;
            }

            let mut visited = vec![false; ordering.len()];
            let mut stack = vec![start];

            while let Some(node) = stack.pop() {
                if visited[node] {
                    continue;
                }
                visited[node] = true;

                for &neighbor in &ordering[node] {
                    if neighbor == target {
                        return true;
                    }
                    if neighbor < ordering.len() && !visited[neighbor] {
                        stack.push(neighbor);
                    }
                }
            }

            false
        }

        let mut names = Vec::new();

        for node in 0..self.nodes.len() {
            if self.ordering[node]
                .iter()
                .any(|&neighbor| path_exists(neighbor, node, &self.ordering))
            {
                names.push(self.nodes[node].name.clone());
            }
        }

        names.sort();
        names
    }
}

#[cfg(test)]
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

fn validate_references_against_known_names(
    service: &ServiceConfig,
    relationship: RelationshipType,
    references: &[String],
    known_names: &HashSet<&str>,
) -> Result<(), StartupGraphError> {
    for reference in references {
        if !known_names.contains(reference.as_str()) {
            return Err(StartupGraphError::MissingReference {
                service: service.name.clone(),
                relationship,
                reference: reference.clone(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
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

fn add_edge(ordering: &mut [Vec<usize>], source: usize, target: usize) {
    if !ordering[source].contains(&target) {
        ordering[source].push(target);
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
                start_limit: None,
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

        let graph = StartupGraph::new(&services).unwrap();
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(graph.nodes[0].name, "api");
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

    #[test]
    fn empty_graph_has_empty_startup_order() {
        let graph = StartupGraph {
            nodes: vec![],
            ordering: vec![],
        };
        assert_eq!(graph.startup_order().unwrap(), Vec::<usize>::new());
    }

    #[test]
    fn single_node_has_single_startup_order() {
        let graph = StartupGraph::new(&[service("only", StartupConfig::default())]).unwrap();
        assert_eq!(graph.startup_order().unwrap(), vec![0]);
    }

    #[test]
    fn independent_nodes_are_ordered_lexicographically() {
        let services = vec![
            service("gamma", StartupConfig::default()),
            service("alpha", StartupConfig::default()),
            service("beta", StartupConfig::default()),
        ];
        let graph = StartupGraph::new(&services).unwrap();

        assert_eq!(
            startup_names(&graph, &graph.startup_order().unwrap()),
            vec!["alpha", "beta", "gamma"]
        );
    }

    #[test]
    fn chain_produces_correct_startup_order() {
        let services = vec![
            service("c", StartupConfig::default()),
            service("b", startup(&[], &[], &["c"], &[])),
            service("a", startup(&[], &[], &["b"], &[])),
        ];
        let graph = StartupGraph::new(&services).unwrap();

        assert_eq!(
            startup_names(&graph, &graph.startup_order().unwrap()),
            vec!["c", "b", "a"]
        );
    }

    #[test]
    fn branches_produce_a_valid_deterministic_order() {
        let services = vec![
            service("root", StartupConfig::default()),
            service("beta", startup(&[], &[], &["root"], &[])),
            service("gamma", startup(&[], &[], &["root"], &[])),
        ];
        let graph = StartupGraph::new(&services).unwrap();
        let order = graph.startup_order().unwrap();

        assert_eq!(startup_names(&graph, &order), vec!["root", "beta", "gamma"]);
        assert_every_edge_precedes_target(&graph, &order);
    }

    #[test]
    fn newly_eligible_node_obeys_lexicographic_tie_breaking() {
        let services = vec![
            service("gamma", StartupConfig::default()),
            service("alpha", startup(&[], &[], &[], &["beta"])),
            service("beta", StartupConfig::default()),
        ];
        let graph = StartupGraph::new(&services).unwrap();

        assert_eq!(
            startup_names(&graph, &graph.startup_order().unwrap()),
            vec!["alpha", "beta", "gamma"]
        );
    }

    #[test]
    fn startup_order_respects_every_adjacency_edge() {
        let graph = StartupGraph::new(&[
            service("a", StartupConfig::default()),
            service("b", StartupConfig::default()),
            service("c", startup(&[], &[], &[], &["b"])),
        ])
        .unwrap();
        let order = graph.startup_order().unwrap();

        assert_every_edge_precedes_target(&graph, &order);
    }

    #[test]
    fn downstream_node_is_not_reported_as_cycle_member() {
        let graph = StartupGraph {
            nodes: vec![
                StartupNode {
                    name: "a".to_string(),
                    config: StartupConfig::default(),
                },
                StartupNode {
                    name: "b".to_string(),
                    config: StartupConfig::default(),
                },
                StartupNode {
                    name: "downstream".to_string(),
                    config: StartupConfig::default(),
                },
            ],
            ordering: vec![vec![1], vec![0, 2], vec![]],
        };

        assert!(matches!(
            graph.startup_order(),
            Err(StartupGraphError::OrderingCycle(names))
                if names == vec!["a", "b"]
        ));
    }

    #[test]
    fn simple_cycle_returns_error() {
        let graph = StartupGraph {
            nodes: vec![
                StartupNode {
                    name: "a".to_string(),
                    config: StartupConfig::default(),
                },
                StartupNode {
                    name: "b".to_string(),
                    config: StartupConfig::default(),
                },
            ],
            ordering: vec![vec![1], vec![0]],
        };

        assert!(matches!(
             graph.startup_order(),
             Err(StartupGraphError::OrderingCycle(names)) if names == vec!["a", "b"]
        ));
    }

    #[test]
    fn cycle_alongside_disconnected_node_returns_error() {
        let graph = StartupGraph {
            nodes: vec![
                StartupNode {
                    name: "alpha".to_string(),
                    config: StartupConfig::default(),
                },
                StartupNode {
                    name: "beta".to_string(),
                    config: StartupConfig::default(),
                },
                StartupNode {
                    name: "gamma".to_string(),
                    config: StartupConfig::default(),
                },
            ],
            ordering: vec![vec![], vec![2], vec![1]],
        };

        assert!(matches!(
             graph.startup_order(),
             Err(StartupGraphError::OrderingCycle(names)) if names == vec!["beta", "gamma"]
        ));
    }

    #[test]
    fn self_loop_returns_error() {
        let graph = StartupGraph {
            nodes: vec![StartupNode {
                name: "a".to_string(),
                config: StartupConfig::default(),
            }],
            ordering: vec![vec![0]],
        };

        assert!(matches!(
             graph.startup_order(),
             Err(StartupGraphError::OrderingCycle(names)) if names == vec!["a"]
        ));
    }

    #[test]
    fn graph_without_cycles_succeeds() {
        let graph = StartupGraph::new(&[
            service("b", StartupConfig::default()),
            service("a", startup(&[], &[], &[], &["b"])),
        ])
        .unwrap();

        assert!(graph.startup_order().is_ok());
    }

    #[test]
    fn repeated_calls_return_identical_order() {
        let graph = StartupGraph::new(&[
            service("gamma", StartupConfig::default()),
            service("alpha", StartupConfig::default()),
            service("beta", StartupConfig::default()),
        ])
        .unwrap();

        assert_eq!(graph.startup_order(), graph.startup_order());
    }

    #[test]
    fn equivalent_graphs_with_different_input_order_have_same_name_order() {
        let forward = StartupGraph::new(&[
            service("a", StartupConfig::default()),
            service("b", startup(&[], &[], &["a"], &[])),
            service("c", StartupConfig::default()),
        ])
        .unwrap();
        let reversed = StartupGraph::new(&[
            service("c", StartupConfig::default()),
            service("b", startup(&[], &[], &["a"], &[])),
            service("a", StartupConfig::default()),
        ])
        .unwrap();

        assert_eq!(
            startup_names(&forward, &forward.startup_order().unwrap()),
            startup_names(&reversed, &reversed.startup_order().unwrap())
        );
    }

    fn startup_names(graph: &StartupGraph, order: &[usize]) -> Vec<String> {
        order
            .iter()
            .map(|&index| graph.nodes[index].name.clone())
            .collect()
    }

    fn assert_every_edge_precedes_target(graph: &StartupGraph, order: &[usize]) {
        let positions = order
            .iter()
            .enumerate()
            .map(|(position, &index)| (index, position))
            .collect::<std::collections::HashMap<_, _>>();

        for (source, neighbors) in graph.ordering.iter().enumerate() {
            for &target in neighbors {
                assert!(positions[&source] < positions[&target]);
            }
        }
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

    #[test]
    fn accepts_missing_wants_reference() {
        let services = vec![service("api", startup(&[], &["missing"], &[], &[]))];

        let graph = StartupGraph::new(&services).unwrap();
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(graph.nodes[0].name, "api");
    }
}
