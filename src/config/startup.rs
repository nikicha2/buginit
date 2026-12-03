#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupConfig {
    pub requires: Vec<String>,
    pub wants: Vec<String>,
    pub after: Vec<String>,
    pub before: Vec<String>,
}
