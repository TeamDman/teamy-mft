use crate::cli::command::profile::list::ProfileListArgs;
use crate::cli::command::profile::reset::ProfileResetArgs;
use crate::cli::command::profile::tutorial::ProfileTutorialArgs;
use arbitrary::Arbitrary;
use facet::Facet;
use figue::{self as args};
use teamy_cancellation::CancellationScope;

#[derive(Facet, Arbitrary, PartialEq, Debug)]
pub struct ProfileArgs {
    #[facet(args::subcommand)]
    pub command: ProfileCommand,
}

#[derive(Facet, Arbitrary, PartialEq, Debug)]
#[repr(u8)]
#[facet(rename_all = "kebab-case")]
pub enum ProfileCommand {
    /// List discovered query rule profiles
    List(ProfileListArgs),
    /// Disable discovered query rule files for one profile by renaming them
    Reset(ProfileResetArgs),
    /// Print an LLM-ready explanation of profile rules plus a sample profile file
    Tutorial(ProfileTutorialArgs),
}

impl ProfileArgs {
    /// # Errors
    ///
    /// Returns an error if the selected profile subcommand fails.
    pub fn invoke(self, cancellation_scope: &CancellationScope) -> eyre::Result<()> {
        match self.command {
            ProfileCommand::List(args) => args.invoke(cancellation_scope),
            ProfileCommand::Reset(args) => args.invoke(cancellation_scope),
            ProfileCommand::Tutorial(args) => args.invoke(cancellation_scope),
        }
    }
}
