use std::{io::Write as _, time::Duration};

use inquire::InquireError;
use tokio::{io::AsyncBufReadExt as _, time::timeout};

use crate::{define_cli_error, unattended, CliError, IOError, UserCancelled};

use super::unattended::require_attended_question;

define_cli_error!(PromptError, "Prompt failed.");

pub(crate) const PRESS_ENTER: &str = "Press Enter to continue...";

/// The error for a failed `inquire` prompt: [`UserCancelled`] for Esc or
/// Ctrl-C, `failure(&error)` for anything else.
pub fn prompt_failure(
    error: InquireError,
    failure: impl FnOnce(&InquireError) -> CliError,
) -> CliError {
    match error {
        InquireError::OperationCanceled | InquireError::OperationInterrupted => {
            UserCancelled::new()
        }
        error => failure(&error),
    }
}

pub fn confirm() -> Result<(), CliError> {
    const PROMPT: &str = "Are you sure?";
    require_attended_question(PROMPT)?;
    match inquire::Confirm::new(PROMPT).prompt() {
        Ok(true) => Ok(()),
        Ok(false) => Err(UserCancelled::new()),
        Err(error) => Err(prompt_failure(error, |e| PromptError::with_debug(e))),
    }
}

pub fn yes_no(prompt: &str) -> Result<bool, CliError> {
    require_attended_question(prompt)?;
    inquire::Confirm::new(prompt)
        .prompt()
        .map_err(|error| prompt_failure(error, |e| PromptError::with_debug(e)))
}

pub fn continue_after_enter(message: Option<&str>) -> Result<(), CliError> {
    let message = message.unwrap_or(PRESS_ENTER);
    require_attended_question(message)?;
    print!("{message}");
    std::io::stdout()
        .flush()
        .map_err(|e| IOError::with_debug(&e))?;
    let mut buffer = String::new();
    std::io::stdin()
        .read_line(&mut buffer)
        .map_err(|e| IOError::with_debug(&e))?;
    Ok(())
}

/// Returns true if the user pressed Enter, false if the timeout expired. An
/// unattended command waits out the timeout without reading input.
pub async fn continue_after_enter_with_timeout(
    t: Duration,
    message: Option<&str>,
) -> Result<bool, CliError> {
    if unattended() {
        tokio::time::sleep(t).await;
        return Ok(false);
    }
    print!("{}", message.unwrap_or(PRESS_ENTER));
    std::io::stdout()
        .flush()
        .map_err(|e| IOError::with_debug(&e))?;

    let mut stdin_reader = tokio::io::BufReader::new(tokio::io::stdin());
    let mut buffer = String::new();

    match timeout(t, stdin_reader.read_line(&mut buffer)).await {
        Ok(Ok(_bytes_read)) => {
            // The user pressed Enter (or typed something and pressed Enter).
            Ok(true)
        }
        Ok(Err(e)) => {
            // An I/O error occurred.
            Err(IOError::with_debug(&e))
        }
        Err(_elapsed) => {
            // The timeout expired.
            println!();
            Ok(false)
        }
    }
}

pub fn ask(prompt: &'static str) -> Result<String, CliError> {
    require_attended_question(prompt)?;
    inquire::Text::new(prompt)
        .with_validator(|x: &str| {
            if x.is_empty() {
                Ok(inquire::validator::Validation::Invalid(
                    inquire::validator::ErrorMessage::Default,
                ))
            } else {
                Ok(inquire::validator::Validation::Valid)
            }
        })
        .prompt()
        .map_err(|error| prompt_failure(error, |e| PromptError::with_debug(e)))
}

pub fn ask_secure(prompt: &'static str) -> Result<String, CliError> {
    require_attended_question(prompt)?;
    inquire::Password::new(prompt)
        .with_validator(|x: &str| {
            if x.is_empty() {
                Ok(inquire::validator::Validation::Invalid(
                    inquire::validator::ErrorMessage::Default,
                ))
            } else {
                Ok(inquire::validator::Validation::Valid)
            }
        })
        .prompt()
        .map_err(|error| prompt_failure(error, |e| PromptError::with_debug(e)))
}

pub fn ask_optional(prompt: &'static str) -> Result<Option<String>, CliError> {
    require_attended_question(prompt)?;
    inquire::Text::new(prompt)
        .prompt()
        .map_err(|error| prompt_failure(error, |e| PromptError::with_debug(e)))
        .map(|x| if x.is_empty() { None } else { Some(x) })
}

// Tests.
// ----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use crate::{
        user_input::unattended_tests::{
            assert_unattended_failure, force_unattended, with_unattended,
        },
        CliErrorKind,
    };

    use super::*;

    #[test]
    fn an_unattended_command_asks_no_question() {
        with_unattended(true, || {
            assert_unattended_failure(confirm(), "\"Are you sure?\"");
            assert_unattended_failure(yes_no("Continue?"), "\"Continue?\"");
            assert_unattended_failure(ask("Username"), "\"Username\"");
            assert_unattended_failure(ask_secure("Password"), "\"Password\"");
            assert_unattended_failure(ask_optional("Comment"), "\"Comment\"");
        });
    }

    #[test]
    fn an_unattended_command_does_not_wait_for_enter() {
        with_unattended(true, || {
            assert_unattended_failure(continue_after_enter(None), "\"Press Enter to continue...\"");
            assert_unattended_failure(
                continue_after_enter(Some("Apply the change set, then press Enter.")),
                "\"Apply the change set, then press Enter.\"",
            );
        });
    }

    #[tokio::test(start_paused = true)]
    async fn an_unattended_pause_lasts_its_timeout_and_reads_no_input() {
        let _unattended = force_unattended(true);
        let pause = Duration::from_secs(30);
        let started = tokio::time::Instant::now();
        let pressed = continue_after_enter_with_timeout(pause, None).await;
        assert!(!pressed.unwrap());
        assert_eq!(started.elapsed(), pause);
    }

    #[test]
    fn esc_and_ctrl_c_are_cancels_and_other_failures_are_not() {
        for error in [
            InquireError::OperationCanceled,
            InquireError::OperationInterrupted,
        ] {
            let cancel = prompt_failure(error, |e| PromptError::with_debug(e));
            assert_eq!(cancel.kind(), CliErrorKind::Cancelled);
        }
        let failure = prompt_failure(InquireError::NotTTY, |e| PromptError::with_debug(e));
        assert_eq!(failure.kind(), CliErrorKind::Failure);
        assert_eq!(failure.message(), "Prompt failed.");
    }
}
