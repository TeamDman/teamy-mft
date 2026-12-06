use crate::cli::command::service::ServiceWatchUsnArgs;
use crate::cli::command::service::install::ServiceInstallArgs;
use crate::cli::command::service::is_running::ServiceIsRunningArgs;
use crate::cli::command::service::logs::ServiceLogsArgs;
use crate::cli::command::service::run::ServiceRunArgs;
use crate::cli::command::service::start::ServiceStartArgs;
use crate::cli::command::service::status::ServiceStatusArgs;
use crate::cli::command::service::stop::ServiceStopArgs;
use crate::cli::command::service::uninstall::ServiceUninstallArgs;
use crate::cli::command::service::upgrade::ServiceUpgradeArgs;
use arbitrary::Arbitrary;
use facet::Facet;
use figue::{self as args};
use teamy_cancellation::CancellationScope;

#[derive(Facet, Arbitrary, PartialEq, Debug)]
pub struct ServiceArgs {
    #[facet(args::subcommand)]
    pub command: ServiceCommand,
}

#[derive(Facet, Arbitrary, PartialEq, Debug)]
#[repr(u8)]
#[facet(rename_all = "kebab-case")]
pub enum ServiceCommand {
    /// Install the machine-wide Windows service and shared cache
    Install(ServiceInstallArgs),
    /// Uninstall the machine-wide Windows service and optionally purge its cache
    Uninstall(ServiceUninstallArgs),
    /// Replace the privileged daemon binary and update the existing service registration
    Upgrade(ServiceUpgradeArgs),
    /// Start the machine-wide Windows service
    Start(ServiceStartArgs),
    /// Stop the machine-wide Windows service if it is running
    Stop(ServiceStopArgs),
    /// Show service registration and runtime status
    Status(ServiceStatusArgs),
    /// Exit successfully when the daemon service is running
    IsRunning(ServiceIsRunningArgs),
    /// Replay and follow daemon logs
    Logs(ServiceLogsArgs),
    /// Internal daemon runtime entrypoint
    Run(ServiceRunArgs),
    /// Watch USN journal topology events without updating indexes
    WatchUsn(ServiceWatchUsnArgs),
}

impl Default for ServiceCommand {
    fn default() -> Self {
        Self::Status(ServiceStatusArgs)
    }
}

impl ServiceArgs {
    /// # Errors
    ///
    /// Returns an error if the selected service subcommand fails.
    pub fn invoke(
        self,
        console_pid: Option<u32>,
        cancellation_scope: CancellationScope,
    ) -> eyre::Result<()> {
        match self.command {
            ServiceCommand::Install(args) => args.invoke(console_pid, &cancellation_scope),
            ServiceCommand::Uninstall(args) => args.invoke(console_pid, &cancellation_scope),
            ServiceCommand::Upgrade(args) => args.invoke(console_pid, &cancellation_scope),
            ServiceCommand::Start(args) => args.invoke(&cancellation_scope),
            ServiceCommand::Stop(args) => args.invoke(console_pid, &cancellation_scope),
            ServiceCommand::Status(args) => args.invoke(&cancellation_scope),
            ServiceCommand::IsRunning(args) => args.invoke(&cancellation_scope),
            ServiceCommand::Logs(args) => args.invoke(),
            ServiceCommand::Run(args) => args.invoke(console_pid, cancellation_scope),
            ServiceCommand::WatchUsn(args) => args.invoke(console_pid, &cancellation_scope),
        }
    }
}
