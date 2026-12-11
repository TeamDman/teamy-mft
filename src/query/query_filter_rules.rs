use crate::query::QueryFilterRuleLine;
use crate::query::RuleDirective;
use eyre::Context;
use globset::GlobBuilder;
use globset::GlobMatcher;
use std::path::Component;
use std::path::Path;
use std::sync::Arc;

pub struct QueryFilterRules {
    matcher_rules: Vec<CompiledRule>,
    default_behavior: DefaultRuleBehavior,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DefaultRuleBehavior {
    Include,
    Exclude,
}

#[derive(Clone)]
struct CompiledRule {
    order: i64,
    declaration_index: usize,
    include: bool,
    semantic_key: String,
    matcher: CompiledPathRule,
}

#[derive(Clone)]
enum CompiledPathRule {
    LiteralSubtree {
        normalized: String,
    },
    Glob {
        normalized_pattern: String,
        matcher: Arc<GlobMatcher>,
    },
}

impl QueryFilterRules {
    /// Build an empty rule set that excludes nothing.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            matcher_rules: Vec::new(),
            default_behavior: DefaultRuleBehavior::Include,
        }
    }

    /// Compile explicit filter rules when non-empty, returning `Ok(None)` when
    /// no filter rules were provided.
    ///
    /// # Errors
    ///
    /// Returns an error if rules declare conflicting defaults or contain an
    /// invalid glob pattern.
    pub fn compile(lines: &[QueryFilterRuleLine]) -> eyre::Result<Option<Self>> {
        if lines.is_empty() {
            return Ok(None);
        }
        Self::from_rule_lines(lines).map(Some)
    }

    /// Compile an explicit ordered list of filter rules into an executable matcher.
    ///
    /// Rules are evaluated in ascending `order` (default `0`), breaking ties by
    /// declaration order; the last matching `INCLUDE` or `EXCLUDE` rule wins.
    ///
    /// # Errors
    ///
    /// Returns an error if rules declare conflicting defaults or contain an
    /// invalid glob pattern.
    pub fn from_rule_lines(lines: &[QueryFilterRuleLine]) -> eyre::Result<Self> {
        let mut matcher_rules = Vec::<CompiledRule>::new();
        let mut default_source: Option<(DefaultRuleBehavior, usize)> = None;

        for (index, line) in lines.iter().enumerate() {
            let rule_number = index + 1;
            match &line.directive {
                RuleDirective::DefaultInclude => match default_source {
                    Some((DefaultRuleBehavior::Exclude, previous_rule)) => {
                        eyre::bail!(
                            "rule #{previous_rule}: conflicting DEFAULT RULE IS EXCLUDE already declared before rule #{rule_number} declared DEFAULT RULE IS INCLUDE"
                        );
                    }
                    None => {
                        default_source = Some((DefaultRuleBehavior::Include, rule_number));
                    }
                    Some((DefaultRuleBehavior::Include, _)) => {}
                },
                RuleDirective::DefaultExclude => match default_source {
                    Some((DefaultRuleBehavior::Include, previous_rule)) => {
                        eyre::bail!(
                            "rule #{previous_rule}: conflicting DEFAULT RULE IS INCLUDE already declared before rule #{rule_number} declared DEFAULT RULE IS EXCLUDE"
                        );
                    }
                    None => {
                        default_source = Some((DefaultRuleBehavior::Exclude, rule_number));
                    }
                    Some((DefaultRuleBehavior::Exclude, _)) => {}
                },
                RuleDirective::Include(pattern) | RuleDirective::Exclude(pattern) => {
                    let matcher = compile_path_rule(pattern, rule_number)?;
                    let semantic_key = matcher.semantic_key();
                    matcher_rules.push(CompiledRule {
                        order: line.order.unwrap_or(0),
                        declaration_index: index,
                        include: matches!(line.directive, RuleDirective::Include(_)),
                        semantic_key,
                        matcher,
                    });
                }
            }
        }

        matcher_rules.sort_by(|left, right| {
            left.order
                .cmp(&right.order)
                .then_with(|| left.declaration_index.cmp(&right.declaration_index))
        });
        // Adjacent identical rules with nothing between them have no effect on
        // last-match-wins evaluation; non-adjacent overrides remain intact.
        matcher_rules.dedup_by(|right, left| {
            left.order == right.order
                && left.include == right.include
                && left.semantic_key == right.semantic_key
        });

        Ok(Self {
            matcher_rules,
            default_behavior: default_source
                .map_or(DefaultRuleBehavior::Include, |(behavior, _)| behavior),
        })
    }

    #[must_use]
    pub fn is_filtered_path(&self, path: &Path) -> bool {
        let normalized_path = normalize_path_like(path);
        let mut include = match self.default_behavior {
            DefaultRuleBehavior::Include => true,
            DefaultRuleBehavior::Exclude => false,
        };

        for rule in &self.matcher_rules {
            if rule.matcher.is_match(&normalized_path) {
                include = rule.include;
            }
        }

        !include
    }
}

impl CompiledPathRule {
    fn is_match(&self, normalized_path: &str) -> bool {
        match self {
            Self::LiteralSubtree { normalized } => {
                normalized_path == normalized
                    || normalized_path
                        .strip_prefix(normalized.as_str())
                        .is_some_and(|suffix| suffix.starts_with('/'))
            }
            Self::Glob { matcher, .. } => matcher.is_match(normalized_path),
        }
    }

    fn semantic_key(&self) -> String {
        match self {
            Self::LiteralSubtree { normalized } => format!("literal:{normalized}"),
            Self::Glob {
                normalized_pattern, ..
            } => format!("glob:{normalized_pattern}"),
        }
    }
}

fn compile_path_rule(pattern: &str, rule_number: usize) -> eyre::Result<CompiledPathRule> {
    let normalized_pattern = normalize_path_like(Path::new(pattern));
    if !contains_glob_metacharacters(pattern) {
        return Ok(CompiledPathRule::LiteralSubtree {
            normalized: normalized_pattern,
        });
    }

    let matcher = GlobBuilder::new(&normalized_pattern)
        .case_insensitive(true)
        .backslash_escape(false)
        .build()
        .wrap_err_with(|| format!("rule #{rule_number}: invalid glob pattern: {pattern}"))?
        .compile_matcher();

    Ok(CompiledPathRule::Glob {
        normalized_pattern,
        matcher: Arc::new(matcher),
    })
}

fn contains_glob_metacharacters(pattern: &str) -> bool {
    pattern
        .chars()
        .any(|ch| matches!(ch, '*' | '?' | '[' | ']' | '{' | '}'))
}

fn normalize_path_like(path: &Path) -> String {
    let mut prefix = String::new();
    let mut has_root_dir = false;
    let mut segments = Vec::<String>::new();

    for component in path.components() {
        match component {
            Component::Prefix(value) => {
                prefix = value.as_os_str().to_string_lossy().replace('\\', "/");
            }
            Component::RootDir => {
                has_root_dir = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if segments.last().is_some_and(|segment| segment != "..") {
                    let _ = segments.pop();
                } else if !has_root_dir {
                    segments.push(String::from(".."));
                }
            }
            Component::Normal(value) => {
                segments.push(value.to_string_lossy().into_owned());
            }
        }
    }

    let mut normalized = String::new();
    if !prefix.is_empty() {
        normalized.push_str(&prefix);
    }
    if has_root_dir && !normalized.ends_with('/') {
        normalized.push('/');
    }
    if !segments.is_empty() {
        if !normalized.is_empty() && !normalized.ends_with('/') {
            normalized.push('/');
        }
        normalized.push_str(&segments.join("/"));
    }
    if normalized.len() > 3 {
        normalized.truncate(normalized.trim_end_matches('/').len());
    }
    normalized.to_ascii_lowercase()
}

impl std::fmt::Debug for QueryFilterRules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueryFilterRules")
            .field("matcher_rule_count", &self.matcher_rules.len())
            .field("default_behavior", &self.default_behavior)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for DefaultRuleBehavior {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Include => f.write_str("Include"),
            Self::Exclude => f.write_str("Exclude"),
        }
    }
}

impl std::fmt::Debug for CompiledPathRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LiteralSubtree { normalized } => f
                .debug_struct("LiteralSubtree")
                .field("normalized", normalized)
                .finish(),
            Self::Glob {
                normalized_pattern, ..
            } => f
                .debug_struct("Glob")
                .field("normalized_pattern", normalized_pattern)
                .finish_non_exhaustive(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::QueryFilterRules;
    use crate::query::QueryFilterRuleLine;
    use crate::query::RuleDirective;
    use std::io::Cursor;
    use std::path::Path;

    #[test]
    fn compile_returns_none_when_no_rules_are_supplied() -> eyre::Result<()> {
        assert!(QueryFilterRules::compile(&[])?.is_none());
        Ok(())
    }

    #[test]
    fn literal_rules_match_descendants() -> eyre::Result<()> {
        let lines = vec![QueryFilterRuleLine::parse(r"EXCLUDE C:\Important\Taxes")?];
        let rules = QueryFilterRules::from_rule_lines(&lines)?;

        assert!(rules.is_filtered_path(Path::new(r"C:\Important\Taxes")));
        assert!(rules.is_filtered_path(Path::new(r"C:\Important\Taxes\2026\return.pdf")));
        assert!(!rules.is_filtered_path(Path::new(r"C:\Important\TaxesBackup\return.pdf")));
        Ok(())
    }

    #[test]
    fn leading_double_star_glob_matches_across_drives() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let lines = vec![QueryFilterRuleLine::parse_resolved(
            r"EXCLUDE **\target\**",
            temp_dir.path(),
            "--rule #1",
        )?];
        let rules = QueryFilterRules::from_rule_lines(&lines)?;

        assert!(rules.is_filtered_path(Path::new(r"C:\Repos\alpha\target\debug\app.exe")));
        assert!(rules.is_filtered_path(Path::new(r"G:\Repos\beta\target\release\app.exe")));
        assert!(!rules.is_filtered_path(Path::new(r"G:\Repos\beta\src\main.rs")));
        Ok(())
    }

    #[test]
    fn relative_dot_and_glob_rules_resolve_against_base_directory() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let lines = QueryFilterRuleLine::parse_lines_resolved(
            "DEFAULT RULE IS EXCLUDE\nINCLUDE src/**\nEXCLUDE .\\src\\generated\\**\n",
            temp_dir.path(),
            "inline",
        )?;
        let rules = QueryFilterRules::from_rule_lines(&lines)?;

        assert!(!rules.is_filtered_path(&temp_dir.path().join("src").join("lib.rs")));
        assert!(
            rules.is_filtered_path(
                &temp_dir
                    .path()
                    .join("src")
                    .join("generated")
                    .join("schema.rs")
            )
        );
        assert!(rules.is_filtered_path(&temp_dir.path().join("tests").join("lib.rs")));
        Ok(())
    }

    #[test]
    fn rules_file_and_reader_skip_comments_and_resolve_from_file_parent() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let nested_dir = temp_dir.path().join("project");
        std::fs::create_dir_all(&nested_dir)?;
        let rules_path = nested_dir.join("filters.txt");
        std::fs::write(
            &rules_path,
            "# allowlist for project\nDEFAULT RULE IS EXCLUDE\n\nINCLUDE .\n",
        )?;

        let file_lines = QueryFilterRuleLine::load_file_resolved(&rules_path, temp_dir.path())?;
        let file_rules = QueryFilterRules::from_rule_lines(&file_lines)?;
        assert!(!file_rules.is_filtered_path(&nested_dir.join("src").join("main.rs")));
        assert!(file_rules.is_filtered_path(&temp_dir.path().join("outside.txt")));

        let stdin_lines = QueryFilterRuleLine::load_reader_resolved(
            Cursor::new("# stdin rules\nEXCLUDE src/secret/**\n"),
            &nested_dir,
            "<stdin>",
        )?;
        let stdin_rules = QueryFilterRules::from_rule_lines(&stdin_lines)?;
        assert!(stdin_rules.is_filtered_path(&nested_dir.join("src").join("secret").join("k.txt")));
        assert!(!stdin_rules.is_filtered_path(&nested_dir.join("src").join("public.txt")));
        Ok(())
    }

    #[test]
    fn git_root_placeholder_resolves_to_nearest_enclosing_repo_root() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let repo_root = temp_dir.path().join("repo");
        let nested_dir = repo_root.join("nested").join("rules");
        std::fs::create_dir_all(repo_root.join(".git"))?;
        std::fs::create_dir_all(&nested_dir)?;

        let lines = QueryFilterRuleLine::parse_lines_resolved(
            "DEFAULT RULE IS EXCLUDE\nINCLUDE {GIT_ROOT}\\docs\n",
            &nested_dir,
            "rules.txt",
        )?;
        let rules = QueryFilterRules::from_rule_lines(&lines)?;

        assert!(!rules.is_filtered_path(&repo_root.join("docs").join("guide.md")));
        assert!(rules.is_filtered_path(&nested_dir.join("docs").join("guide.md")));
        Ok(())
    }

    #[test]
    fn git_root_placeholder_requires_enclosing_repo_root() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let error = QueryFilterRuleLine::parse_resolved(
            r"INCLUDE {GIT_ROOT}\docs",
            temp_dir.path(),
            "--rule #1",
        )
        .expect_err("missing git root should fail");

        assert!(
            error
                .to_string()
                .contains("uses {GIT_ROOT} but no enclosing git root was found")
        );
        Ok(())
    }

    #[test]
    fn ordered_rules_and_declaration_order_use_last_matching_rule() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let lines = QueryFilterRuleLine::parse_lines_resolved(
            "ORDER 200 EXCLUDE .\nORDER 100 INCLUDE src/**/*.java\n",
            temp_dir.path(),
            "rules.txt",
        )?;
        let rules = QueryFilterRules::from_rule_lines(&lines)?;
        assert!(rules.is_filtered_path(&temp_dir.path().join("src").join("Main.java")));

        let declaration_lines = QueryFilterRuleLine::parse_lines_resolved(
            "INCLUDE .\nEXCLUDE secret\nINCLUDE .\n",
            temp_dir.path(),
            "rules.txt",
        )?;
        let declaration_rules = QueryFilterRules::from_rule_lines(&declaration_lines)?;
        assert!(!declaration_rules.is_filtered_path(&temp_dir.path().join("secret").join("a.txt")));
        Ok(())
    }

    #[test]
    fn conflicting_defaults_are_rejected() -> eyre::Result<()> {
        let lines = vec![
            QueryFilterRuleLine::parse("DEFAULT RULE IS INCLUDE")?,
            QueryFilterRuleLine::parse("DEFAULT RULE IS EXCLUDE")?,
        ];
        let error = QueryFilterRules::from_rule_lines(&lines)
            .expect_err("conflicting defaults should fail");

        assert!(error.to_string().contains("conflicting DEFAULT RULE"));
        Ok(())
    }

    #[test]
    fn invalid_glob_is_rejected() -> eyre::Result<()> {
        let lines = vec![QueryFilterRuleLine::parse("INCLUDE [")?];
        let error =
            QueryFilterRules::from_rule_lines(&lines).expect_err("invalid glob syntax should fail");

        assert!(error.to_string().contains("invalid glob pattern"));
        Ok(())
    }

    #[test]
    fn parse_ordered_include_rule_and_adjacent_deduplication() -> eyre::Result<()> {
        let first = QueryFilterRuleLine::parse(r"ORDER 10 INCLUDE C:\Repos\**\*.java")?;
        let second = QueryFilterRuleLine::parse(r"ORDER 10 INCLUDE C:\Repos\**\*.java")?;

        assert_eq!(first.order, Some(10));
        assert_eq!(
            first.directive,
            RuleDirective::Include(String::from(r"C:\Repos\**\*.java"))
        );

        let rules = QueryFilterRules::from_rule_lines(&[first, second])?;
        assert_eq!(rules.matcher_rules.len(), 1);
        Ok(())
    }
}
