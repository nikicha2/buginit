use super::StartupNode;

#[allow(dead_code)]
pub(crate) struct StartupGraph {
    pub nodes: Vec<StartupNode>,
    pub ordering: Vec<Vec<usize>>,
}

#[cfg(test)]
mod tests {
    use crate::config::StartupConfig;

    use super::*;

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
}
