use facet::Facet;
use std::fmt::Display;

#[derive(Debug, Clone, PartialEq, Eq, Facet)]
#[repr(u8)]
pub enum RuleDirective {
    DefaultInclude,
    DefaultExclude,
    Include(String),
    Exclude(String),
}

impl RuleDirective {
    #[must_use]
    pub fn pattern(&self) -> Option<&str> {
        match self {
            Self::Include(pattern) | Self::Exclude(pattern) => Some(pattern),
            Self::DefaultInclude | Self::DefaultExclude => None,
        }
    }
}

impl Display for RuleDirective {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DefaultInclude => write!(f, "DEFAULT RULE IS INCLUDE"),
            Self::DefaultExclude => write!(f, "DEFAULT RULE IS EXCLUDE"),
            Self::Include(pattern) => write!(f, "INCLUDE {pattern}"),
            Self::Exclude(pattern) => write!(f, "EXCLUDE {pattern}"),
        }
    }
}
