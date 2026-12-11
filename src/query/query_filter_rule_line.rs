use crate::query::RuleDirective;
use eyre::Context;
use facet::Facet;
use std::fmt::Display;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

/// One parsed filter rule directive with an optional explicit evaluation `ORDER`.
#[derive(Debug, Clone, PartialEq, Eq, Facet)]
pub struct QueryFilterRuleLine {
    pub order: Option<i64>,
    pub directive: RuleDirective,
}

impl QueryFilterRuleLine {
    /// Parse a single rule line without resolving relative paths or `{GIT_ROOT}`.
    ///
    /// # Errors
    ///
    /// Returns an error if the rule syntax is empty or unsupported.
    pub fn parse(raw: &str) -> eyre::Result<Self> {
        let trimmed = raw.trim();
        parse_rule_line(trimmed)
            .ok_or_else(|| eyre::eyre!("unsupported filter rule syntax: {trimmed}"))
    }

    /// Parse a single rule line and resolve any relative path or `{GIT_ROOT}`
    /// placeholder against `base_dir`.
    ///
    /// Patterns starting with `**/` or `**\` stay cross-drive globs and are not
    /// prefixed with `base_dir`.
    ///
    /// # Errors
    ///
    /// Returns an error if the rule syntax is unsupported or `{GIT_ROOT}` has no
    /// enclosing git repository above `base_dir`.
    pub fn parse_resolved(raw: &str, base_dir: &Path, source_label: &str) -> eyre::Result<Self> {
        let trimmed = raw.trim();
        let Some(mut line) = parse_rule_line(trimmed) else {
            eyre::bail!("{source_label}: unsupported filter rule syntax: {trimmed}");
        };
        line.resolve_in_dir(base_dir, source_label)?;
        Ok(line)
    }

    /// Parse multi-line rule text (skipping blank lines and `#` comments) and
    /// resolve relative patterns against `base_dir`.
    ///
    /// # Errors
    ///
    /// Returns an error if any non-comment line has unsupported syntax or an
    /// unresolvable `{GIT_ROOT}` placeholder.
    pub fn parse_lines_resolved(
        contents: &str,
        base_dir: &Path,
        source_label: &str,
    ) -> eyre::Result<Vec<Self>> {
        let mut rules = Vec::new();
        for (index, line) in contents.lines().enumerate() {
            let line_number = index + 1;
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let location = format!("{source_label}:{line_number}");
            rules.push(Self::parse_resolved(trimmed, base_dir, &location)?);
        }
        Ok(rules)
    }

    /// Read and parse an explicit rules file, resolving relative patterns against
    /// the file's parent directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or contains invalid rules.
    pub fn load_file_resolved(path: &Path, fallback_dir: &Path) -> eyre::Result<Vec<Self>> {
        let resolved_path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            fallback_dir.join(path)
        };
        let contents = std::fs::read_to_string(&resolved_path).wrap_err_with(|| {
            format!(
                "Failed reading filter rules file {}",
                resolved_path.display()
            )
        })?;
        let base_dir = resolved_path.parent().unwrap_or(fallback_dir);
        let source_label = resolved_path.display().to_string();
        Self::parse_lines_resolved(&contents, base_dir, &source_label)
    }

    /// Read and parse UTF-8 rules from a reader (such as stdin), resolving relative
    /// patterns against `base_dir`.
    ///
    /// # Errors
    ///
    /// Returns an error if reading fails or any rule line is invalid.
    pub fn load_reader_resolved(
        mut reader: impl Read,
        base_dir: &Path,
        source_label: &str,
    ) -> eyre::Result<Vec<Self>> {
        let mut contents = String::new();
        reader
            .read_to_string(&mut contents)
            .wrap_err_with(|| format!("Failed reading filter rules from {source_label}"))?;
        Self::parse_lines_resolved(&contents, base_dir, source_label)
    }

    /// Resolve relative path patterns and `{GIT_ROOT}` placeholders in place.
    ///
    /// # Errors
    ///
    /// Returns an error if `{GIT_ROOT}` is used without an enclosing git root.
    pub fn resolve_in_dir(&mut self, base_dir: &Path, source_label: &str) -> eyre::Result<()> {
        match &mut self.directive {
            RuleDirective::Include(pattern) | RuleDirective::Exclude(pattern) => {
                *pattern = resolve_rule_pattern(pattern, base_dir, source_label)?;
            }
            RuleDirective::DefaultInclude | RuleDirective::DefaultExclude => {}
        }
        Ok(())
    }
}

impl Display for QueryFilterRuleLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(order) = self.order {
            write!(f, "ORDER {order} {}", self.directive)
        } else {
            write!(f, "{}", self.directive)
        }
    }
}

fn parse_rule_line(trimmed: &str) -> Option<QueryFilterRuleLine> {
    if trimmed.eq_ignore_ascii_case("DEFAULT RULE IS INCLUDE") {
        return Some(QueryFilterRuleLine {
            order: None,
            directive: RuleDirective::DefaultInclude,
        });
    }
    if trimmed.eq_ignore_ascii_case("DEFAULT RULE IS EXCLUDE") {
        return Some(QueryFilterRuleLine {
            order: None,
            directive: RuleDirective::DefaultExclude,
        });
    }

    if let Some(rest) = strip_case_insensitive_prefix(trimmed, "ORDER ") {
        let (order, tail) = rest.split_once(char::is_whitespace)?;
        let order = order.parse::<i64>().ok()?;
        let tail = tail.trim_start();
        let directive = parse_include_exclude_directive(tail)?;
        return Some(QueryFilterRuleLine {
            order: Some(order),
            directive,
        });
    }

    Some(QueryFilterRuleLine {
        order: None,
        directive: parse_include_exclude_directive(trimmed)?,
    })
}

fn parse_include_exclude_directive(trimmed: &str) -> Option<RuleDirective> {
    if let Some(pattern) = strip_case_insensitive_prefix(trimmed, "INCLUDE ") {
        let pattern = pattern.trim();
        if pattern.is_empty() {
            return None;
        }
        return Some(RuleDirective::Include(pattern.to_owned()));
    }

    if let Some(pattern) = strip_case_insensitive_prefix(trimmed, "EXCLUDE ") {
        let pattern = pattern.trim();
        if pattern.is_empty() {
            return None;
        }
        return Some(RuleDirective::Exclude(pattern.to_owned()));
    }

    None
}

fn strip_case_insensitive_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())
        .filter(|candidate| candidate.eq_ignore_ascii_case(prefix))
        .map(|_| &value[prefix.len()..])
}

fn resolve_rule_pattern(
    pattern: &str,
    base_dir: &Path,
    source_label: &str,
) -> eyre::Result<String> {
    let expanded = if pattern.contains("{GIT_ROOT}") {
        let git_root = nearest_git_root(base_dir).ok_or_else(|| {
            eyre::eyre!(
                "{source_label}: `{pattern}` uses {{GIT_ROOT}} but no enclosing git root was found"
            )
        })?;
        pattern.replace("{GIT_ROOT}", &git_root.to_string_lossy())
    } else {
        pattern.to_owned()
    };

    if expanded.starts_with("**/") || expanded.starts_with("**\\") {
        return Ok(expanded);
    }

    let pattern_path = Path::new(expanded.as_str());
    if pattern_path.is_absolute() {
        return Ok(expanded);
    }

    Ok(base_dir.join(pattern_path).to_string_lossy().into_owned())
}

fn nearest_git_root(start_dir: &Path) -> Option<PathBuf> {
    let mut current = Some(start_dir);
    while let Some(candidate) = current {
        if candidate.join(".git").exists() {
            return Some(candidate.to_path_buf());
        }
        current = candidate.parent();
    }
    None
}
