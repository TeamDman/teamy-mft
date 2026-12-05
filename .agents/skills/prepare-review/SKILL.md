---
name: prepare-review
description: 'Changes that should be automatically staged in git to keep the user focused on the important changes'
---

The user uses git staging to review changes made by the agent.
When the user asks the agent to prepare for review, the following changes are to be automatically staged in git, leaving the user to review the hunks with higher semantic density.

Staging is to be done with line-level fidelity or any higher precision, you must stage only the relevant lines when appropriate; if the entire file is matched by the criteria, you may stage the entire file, but if only part of the file matches these directions, then you must stage only those parts.

Import/use statements - Stage all changes to import and `use` statements in `.rs` files, including at the top of the file and within any test modules, including `pub use` statements.

Module declarations - Stage all changes to `mod` and `pub mod` declarations in `.rs` files.

Import qualifications - Stage all changes that replace qualified `use` statements with unqualified ones, e.g., replacing `crate::search_index::search_index_bytes::ParsedSearchIndex` with `ParsedSearchIndex` + `use crate::search_index::search_index_bytes::ParsedSearchIndex;`

Planning files - Stage all changes to `.md` files that document resumeable implementation planning.