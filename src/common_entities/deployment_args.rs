use clap::Args;
use strum::IntoEnumIterator as _;

use crate::{
    define_cli_user_error, given_or_ask, CliError, DeploymentEnv, Selectable as _, UserPreferences,
};

// Definitions.
// ----------------------------------------------------------------------------

/// The environment flags as an error names them.
const ENV_FLAGS: &str = "--sandbox, --staging or --production";

define_cli_user_error!(
    SeveralEnvironments,
    "Pass only one of {flags}.",
    { flags: &str }
);

/// Key under which the sandbox account is remembered in the user preferences.
const SANDBOX_ACCOUNT_ID_KEY: &str = "sandbox_account_id";

/// The flags that say which environment a command works on, flattened into
/// its arguments.
#[derive(Args, Debug, Clone, Default)]
#[group(required = false, multiple = false)]
pub struct DeploymentEnvArgs {
    /// Work on the sandbox environment.
    #[arg(long, global = true)]
    sandbox: bool,

    /// Work on the staging environment.
    #[arg(long, global = true)]
    staging: bool,

    /// Work on the production environment.
    #[arg(long, global = true)]
    production: bool,
}

/// The flag that names the sandbox account, which every developer has their
/// own of, flattened into the arguments of a command that can work on the
/// sandbox.
#[derive(Args, Debug, Clone, Default)]
pub struct SandboxAccountArgs {
    /// AWS account ID of the sandbox, in place of the remembered one.
    #[arg(long, global = true, value_name = "ID")]
    sandbox_account_id: Option<String>,
}

// Public interface.
// ----------------------------------------------------------------------------

impl DeploymentEnvArgs {
    /// The environment a flag names, or else the one the user selects.
    pub fn get_or_ask(&self) -> Result<DeploymentEnv, CliError> {
        given_or_ask(ENV_FLAGS, self.given()?, || DeploymentEnv::iter().select())
    }

    /// Clap applies the group's exclusion only among flags written at one
    /// level of the command line, not to one before and one after a
    /// subcommand, so it is checked here.
    fn given(&self) -> Result<Option<DeploymentEnv>, CliError> {
        let given = [
            (self.sandbox, DeploymentEnv::Sandbox),
            (self.staging, DeploymentEnv::Staging),
            (self.production, DeploymentEnv::Production),
        ]
        .into_iter()
        .filter_map(|(passed, env)| passed.then_some(env))
        .collect::<Vec<_>>();
        match given.as_slice() {
            [] => Ok(None),
            [env] => Ok(Some(*env)),
            _ => Err(SeveralEnvironments::new(ENV_FLAGS)),
        }
    }
}

impl SandboxAccountArgs {
    /// The account the flag names, or else the one the user enters, where
    /// Enter keeps the remembered one. Empty when the user enters none.
    pub fn get_or_ask(&self, preferences: &mut UserPreferences) -> Result<String, CliError> {
        Ok(preferences
            .given_or_ask_pref(
                "--sandbox-account-id",
                self.sandbox_account_id.clone(),
                SANDBOX_ACCOUNT_ID_KEY,
                "Sandbox account ID",
            )?
            .unwrap_or_default())
    }
}

// Tests.
// ----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::user_input::unattended_tests::{assert_unattended_failure, with_unattended};

    use super::*;

    #[derive(Parser)]
    struct Command {
        #[command(subcommand)]
        step: Option<Step>,
        #[command(flatten)]
        env: DeploymentEnvArgs,
        #[command(flatten)]
        sandbox_account: SandboxAccountArgs,
    }

    #[derive(clap::Subcommand)]
    enum Step {
        Infrastructure,
    }

    fn preferences() -> (tempfile::TempDir, UserPreferences) {
        let dir = tempfile::tempdir().unwrap();
        let preferences = UserPreferences::new(dir.path().join("cli.yaml"), "test").unwrap();
        (dir, preferences)
    }

    #[test]
    fn the_flags_answer_for_an_unattended_command() {
        with_unattended(true, || {
            let command =
                Command::parse_from(["cmd", "--staging", "--sandbox-account-id", "123456789012"]);
            assert_eq!(command.env.get_or_ask().unwrap(), DeploymentEnv::Staging);
            let (_dir, mut preferences) = preferences();
            let account = command.sandbox_account.get_or_ask(&mut preferences);
            assert_eq!(account.unwrap(), "123456789012");
        });
    }

    #[test]
    fn an_unattended_command_without_the_flags_names_them() {
        with_unattended(true, || {
            let command = Command::parse_from(["cmd"]);
            assert_unattended_failure(
                command.env.get_or_ask(),
                "pass --sandbox, --staging or --production.",
            );
            let (_dir, mut preferences) = preferences();
            assert_unattended_failure(
                command.sandbox_account.get_or_ask(&mut preferences),
                "pass --sandbox-account-id.",
            );
        });
    }

    #[test]
    fn the_account_given_once_is_remembered_for_the_next_unattended_run() {
        with_unattended(true, || {
            let (_dir, mut preferences) = preferences();
            let given = Command::parse_from(["cmd", "--sandbox-account-id", "123456789012"]);
            given.sandbox_account.get_or_ask(&mut preferences).unwrap();
            let next = Command::parse_from(["cmd"]);
            let account = next.sandbox_account.get_or_ask(&mut preferences);
            assert_eq!(account.unwrap(), "123456789012");
        });
    }

    #[test]
    fn two_environments_are_refused_wherever_the_flags_stand() {
        for line in [
            ["cmd", "--sandbox", "infrastructure", "--production"],
            ["cmd", "infrastructure", "--sandbox", "--production"],
        ] {
            let error = Command::parse_from(line).env.get_or_ask().unwrap_err();
            assert_eq!(error.kind(), crate::CliErrorKind::User);
            assert_eq!(
                error.message(),
                "Pass only one of --sandbox, --staging or --production."
            );
        }
        let after = Command::parse_from(["cmd", "infrastructure", "--staging"]);
        assert_eq!(after.env.get_or_ask().unwrap(), DeploymentEnv::Staging);
    }

    #[test]
    fn the_environment_flags_exclude_each_other_but_not_the_account() {
        assert!(Command::try_parse_from(["cmd", "--sandbox", "--staging"]).is_err());
        assert!(Command::try_parse_from(["cmd", "--sandbox", "--sandbox-account-id", "1"]).is_ok());
    }
}
