use crate::query::QueryFilterRuleLine;
use crate::query::QueryLimit;
use crate::query::QueryRule;
use crate::query::QueryString;
use crate::windows_utils::storage::DriveLetterPattern;
use facet::Facet;

#[derive(Facet, PartialEq, Eq, Debug, Default, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Query visibility flags map directly to independent filtering toggles"
)]
pub struct QueryPlan {
    pub query: QueryString,
    /// Restrict results to these paths. Directories include descendants; files match exactly. Multiple entries are `OR`ed.
    pub r#in: Vec<String>,
    /// Explicit path filter rules evaluated in ascending `order`, then declaration order.
    pub filter_rules: Vec<QueryFilterRuleLine>,
    /// Drive letter pattern to match drives whose cached MFTs will be queried (e.g., "*", "C", "CD", "C,D").
    pub drive_letter_pattern: DriveLetterPattern,
    /// Maximum number of results to show.
    pub limit: QueryLimit,
    /// Include paths that contain one or more deleted MFT entries.
    pub include_deleted: bool,
    /// Show only paths that contain one or more deleted MFT entries.
    pub only_deleted: bool,
    /// Include paths filtered out by `filter_rules`.
    pub show_filtered: bool,
    /// Show only paths filtered out by `filter_rules`.
    pub only_filtered: bool,
}

impl QueryPlan {
    #[must_use]
    pub fn single_rule(rule: QueryRule) -> Self {
        Self {
            query: QueryString::single_rule(rule),
            ..Default::default()
        }
    }

    /// Build a query plan from positional query inputs (`AND` by default, `|` for `OR`).
    ///
    /// # Errors
    ///
    /// Returns an error if any query input cannot be parsed into a valid query
    /// string.
    pub fn parse_inputs(query_inputs: &[String]) -> eyre::Result<Self> {
        Ok(Self {
            query: QueryString::parse_inputs(query_inputs)?,
            ..Default::default()
        })
    }

    /// Create a new `QueryPlan` with the given query pattern and all other options at their defaults.
    ///
    /// # Panics
    ///
    /// Panics if the provided pattern is not a valid single query.
    pub fn new(pattern: impl Into<String>) -> Self {
        Self::parse_inputs(&[pattern.into()]).expect("single non-empty query should parse")
    }
}

#[cfg(test)]
mod tests {
    use super::QueryPlan;
    use crate::query::MatchingRowIndices;
    use crate::query::QueryNeedle;
    use crate::query::QueryRule;

    fn matching_paths(query_inputs: &[&str], paths: &[&str]) -> Vec<String> {
        let query_inputs = query_inputs
            .iter()
            .map(|value| (*value).to_owned())
            .collect::<Vec<_>>();
        let plan = QueryPlan::parse_inputs(&query_inputs).expect("query should parse");
        paths
            .iter()
            .copied()
            .filter(|path| plan.query.matches(path))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn suffix_rule_matches_extension_case_insensitively() {
        assert_eq!(
            matching_paths(&[".webm>"], &["a.txt", "c.WEBM"]),
            vec!["c.WEBM"]
        );
    }

    #[test]
    fn contains_rule_matches_case_insensitively() {
        assert_eq!(
            matching_paths(&["flower"], &["FLOWER.jar", "trees.zip"]),
            vec!["FLOWER.jar"]
        );
    }

    #[test]
    fn prefix_rule_matches_case_insensitively() {
        assert_eq!(
            matching_paths(&["<flow"], &["FLOWER.jar", "reflower.zip", "trees.zip"]),
            vec!["FLOWER.jar"]
        );
    }

    #[test]
    fn whitespace_separated_terms_are_anded_within_one_group() {
        assert_eq!(
            matching_paths(
                &["flower .jar>"],
                &["flower.jar", "flower.zip", "other.jar"]
            ),
            vec!["flower.jar"]
        );
    }

    #[test]
    fn repeated_positional_args_are_anded() {
        assert_eq!(
            matching_paths(
                &["flower", ".jar>"],
                &["flower.jar", "flower.zip", "other.jar", "trees.zip"]
            ),
            vec!["flower.jar"]
        );
    }

    #[test]
    fn repeated_positional_args_and_whitespace_separated_terms_unify_to_the_same_plan() {
        let via_single_arg = QueryPlan::parse_inputs(&[String::from("flower .jar>")]).unwrap();
        let via_args =
            QueryPlan::parse_inputs(&[String::from("flower"), String::from(".jar>")]).unwrap();
        assert_eq!(via_single_arg, via_args);
    }

    #[test]
    fn pipe_separator_within_one_argument_is_ored() {
        assert_eq!(
            matching_paths(
                &["flower .jar> | trees.zip"],
                &["flower.jar", "trees.zip", "other.bin"]
            ),
            vec!["flower.jar", "trees.zip"]
        );
    }

    #[test]
    fn standalone_pipe_argument_is_ored_and_matches_inline_pipe_plan() {
        let via_inline_pipe =
            QueryPlan::parse_inputs(&[String::from("flower .jar> | trees.zip")]).unwrap();
        let via_pipe_arg = QueryPlan::parse_inputs(&[
            String::from("flower"),
            String::from(".jar>"),
            String::from("|"),
            String::from("trees.zip"),
        ])
        .unwrap();
        assert_eq!(via_inline_pipe, via_pipe_arg);
        assert_eq!(
            matching_paths(
                &["flower", ".jar>", "|", "trees.zip"],
                &["flower.jar", "flower.zip", "trees.zip", "other.bin"]
            ),
            vec!["flower.jar", "trees.zip"]
        );
    }

    #[test]
    fn and_binds_tighter_than_or_across_arguments() {
        let plan = QueryPlan::parse_inputs(&[String::from("alpha | beta"), String::from("gamma")])
            .unwrap();
        assert_eq!(plan.query.to_string(), "alpha | beta gamma");
        assert_eq!(
            matching_paths(
                &["alpha | beta", "gamma"],
                &["alpha.txt", "beta.txt", "gamma.txt", "beta-gamma.txt"]
            ),
            vec!["alpha.txt", "beta-gamma.txt"]
        );
    }

    #[test]
    fn apostrophe_is_treated_as_a_literal_query_character() {
        assert_eq!(
            matching_paths(
                &["o'connor", ".txt>", "|", "trees"],
                &["O'Connor.txt", "oconnor.txt", "trees.zip"]
            ),
            vec!["O'Connor.txt", "trees.zip"]
        );
    }

    #[test]
    fn multiple_pipe_segments_and_blank_segments_are_ignored() {
        let plan = QueryPlan::parse_inputs(&[String::from(" | flower .jar> |  | trees.zip | ")])
            .expect("query with blank pipe segments should parse");
        assert_eq!(plan.query.groups.len(), 2);
        assert_eq!(
            matching_paths(
                &[" | flower .jar> |  | trees.zip | "],
                &["flower.jar", "trees.zip", "other bin.txt", "other.bin"]
            ),
            vec!["flower.jar", "trees.zip"]
        );
    }

    #[test]
    fn postings_candidate_rows_follow_or_of_ands_semantics() {
        let plan = QueryPlan::parse_inputs(&[
            String::from("alpha"),
            String::from("beta"),
            String::from("|"),
            String::from("gamma"),
        ])
        .expect("query should parse");

        let candidates = plan
            .query
            .matching_row_index_candidates(&|rule| {
                Ok(match format!("{rule:?}").as_str() {
                    "ContainsCaseInsensitive(AsciiLower([97, 108, 112, 104, 97]))" => {
                        MatchingRowIndices::RowIndices(vec![0, 1, 3])
                    }
                    "ContainsCaseInsensitive(AsciiLower([98, 101, 116, 97]))" => {
                        MatchingRowIndices::RowIndices(vec![1, 2, 3])
                    }
                    "ContainsCaseInsensitive(AsciiLower([103, 97, 109, 109, 97]))" => {
                        MatchingRowIndices::RowIndices(vec![5])
                    }
                    other => panic!("unexpected rule: {other}"),
                })
            })
            .expect("candidate lookup should succeed");

        assert_eq!(candidates, MatchingRowIndices::RowIndices(vec![1, 3, 5]));
    }

    #[test]
    fn empty_inputs_are_rejected() {
        for query_inputs in [
            vec![],
            vec![String::new()],
            vec![String::from("flower"), String::new()],
            vec![String::from("|")],
            vec![String::from(" | ")],
        ] {
            let _error = QueryPlan::parse_inputs(&query_inputs)
                .expect_err("empty or pipe-only query inputs should be rejected");
        }
    }

    #[test]
    fn whitespace_only_argument_combines_with_adjacent_terms_via_and() {
        let plan = QueryPlan::parse_inputs(&[
            String::from("alpha"),
            String::from("   "),
            String::from("beta"),
        ])
        .expect("query should parse");

        assert!(plan.query.matches("alpha   beta"));
        assert!(!plan.query.matches("alpha beta"));
        assert!(!plan.query.matches("alpha   gamma"));
    }

    #[test]
    fn empty_exact_syntax_now_builds_a_match_all_rule() {
        let query_inputs = vec!["<>".to_owned()];
        let plan = QueryPlan::parse_inputs(&query_inputs).expect("match-all query should parse");

        assert!(plan.query.matches("alpha/beta.txt"));
        assert!(plan.query.matches(""));
    }

    #[test]
    fn whitespace_only_inputs_are_preserved_as_literal_queries() {
        let query_inputs = vec!["   ".to_owned()];
        let plan = QueryPlan::parse_inputs(&query_inputs).expect("query should parse");

        assert!(plan.query.matches("alpha   beta"));
        assert!(!plan.query.matches("alphabet"));
    }

    #[test]
    fn preprocessed_normalized_haystack_matches_the_same_result() {
        let query_inputs = vec!["FLOWER .jar>".to_owned()];
        let plan = QueryPlan::parse_inputs(&query_inputs).expect("query should parse");

        assert!(
            plan.query
                .matches_preprocessed("Flower.JAR", Some("flower.jar"))
        );
        assert!(
            !plan
                .query
                .matches_preprocessed("Flower.ZIP", Some("flower.zip"))
        );
    }

    #[test]
    fn rules_match_against_individual_path_segments() {
        assert_eq!(
            matching_paths(
                &["a b c"],
                &[
                    "a b c.txt",
                    "abc.txt",
                    "bca.txt",
                    "a/b/d/c.txt",
                    "a/d/e.txt"
                ]
            ),
            vec!["a b c.txt", "abc.txt", "bca.txt", "a/b/d/c.txt"]
        );
    }

    #[test]
    fn rule_does_not_match_across_path_separators() {
        assert_eq!(
            matching_paths(&["alpha/beta"], &["alpha/beta.txt", "alpha-beta.txt"]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn suffix_rules_apply_only_to_terminal_segments() {
        assert_eq!(
            matching_paths(&[".txt>"], &["a/b/c.txt", "a/b/c.zip", "a/.txt/c.zip"]),
            vec!["a/b/c.txt"]
        );
    }

    #[test]
    fn suffix_rules_do_not_match_non_terminal_segments() {
        assert_eq!(
            matching_paths(
                &[".git>"],
                &[
                    "repo/project.git",
                    "repo/.git/objects/pack/pack-a.rev",
                    "repo/.git/refs/remotes/origin/main"
                ]
            ),
            vec!["repo/project.git"]
        );
    }

    #[test]
    fn exact_rules_match_only_terminal_segments_case_insensitively() {
        assert_eq!(
            matching_paths(
                &["<package.json>"],
                &[
                    "repo/package.json",
                    "repo/PACKAGE.JSON",
                    "repo/my-package.json",
                    "repo/package.json.backup",
                    "repo/package.json/README.md"
                ]
            ),
            vec!["repo/package.json", "repo/PACKAGE.JSON"]
        );
    }

    #[test]
    fn exact_rules_do_not_match_non_terminal_segments() {
        assert_eq!(
            matching_paths(
                &["<.git>"],
                &[
                    "repo/.git",
                    "repo/.git/objects/pack/pack-a.rev",
                    "repo/project.git"
                ]
            ),
            vec!["repo/.git"]
        );
    }

    #[test]
    fn match_all_rule_matches_every_candidate_path() {
        assert_eq!(
            matching_paths(&["<>"], &["repo/.git", "repo/src/main.rs", "README"]),
            vec!["repo/.git", "repo/src/main.rs", "README"]
        );
    }

    #[test]
    fn windows_invalid_query_characters_are_rejected_eagerly() {
        let query_inputs = vec!["flower?.jar".to_owned()];
        let error = QueryPlan::parse_inputs(&query_inputs).expect_err("query should be rejected");
        assert!(
            error
                .to_string()
                .contains("Windows-invalid path character '?'")
        );
    }

    #[test]
    fn double_quote_is_rejected_eagerly() {
        let query_inputs = vec!["flower\".jar".to_owned()];
        let error = QueryPlan::parse_inputs(&query_inputs).expect_err("query should be rejected");
        assert!(
            error
                .to_string()
                .contains("Windows-invalid path character '\"'")
        );
    }

    #[test]
    fn colon_is_rejected_outside_a_drive_designator() {
        let query_inputs = vec!["flower:jar".to_owned()];
        let error = QueryPlan::parse_inputs(&query_inputs).expect_err("query should be rejected");
        assert!(
            error
                .to_string()
                .contains("unsupported ':' outside a drive designator")
        );
    }

    #[test]
    fn drive_designators_are_allowed_in_queries() {
        let query_inputs = vec!["C:\\src .txt>".to_owned()];
        QueryPlan::parse_inputs(&query_inputs).expect("query should parse");
    }

    #[test]
    fn single_rule_builds_one_group_with_one_rule() {
        let plan =
            QueryPlan::single_rule(QueryRule::EndsWithCaseInsensitive(QueryNeedle::new(".jar")));

        assert_eq!(plan.query.groups.len(), 1);
        assert_eq!(plan.query.groups[0].rules.len(), 1);
        assert!(plan.query.matches("flower.jar"));
        assert!(!plan.query.matches("flower.zip"));
    }

    #[test]
    fn single_exact_rule_builds_one_group_with_one_rule() {
        let plan = QueryPlan::single_rule(QueryRule::EqualsCaseInsensitive(QueryNeedle::new(
            "Cargo.toml",
        )));

        assert_eq!(plan.query.groups.len(), 1);
        assert_eq!(plan.query.groups[0].rules.len(), 1);
        assert!(plan.query.matches("repo/cargo.toml"));
        assert!(!plan.query.matches("repo/my-cargo.toml"));
        assert!(!plan.query.matches("repo/Cargo.toml.backup"));
    }
}
