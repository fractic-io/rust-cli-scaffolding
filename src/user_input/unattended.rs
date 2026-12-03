//! Commands that nobody attends. A program started by an agent, a timer or a
//! script has no one to answer a question, so with [`UNATTENDED_ENV`] set every
//! question of this crate takes the answer it already has (a flag, a
//! remembered preference) or fails at once, and nothing waits for input.

use std::sync::OnceLock;

use crate::{define_cli_user_error, CliError};

// Definitions.
// ----------------------------------------------------------------------------

/// Set to anything but empty or `0`, this environment variable says that
/// nobody is at the terminal of the commands started with it. Whoever starts
/// commands unattended sets it for them. A program that does have someone
/// answering inside such an environment, like a test harness that types the
/// answers, starts its commands with `0`.
pub const UNATTENDED_ENV: &str = "FRACTIC_CLI_UNATTENDED";

define_cli_user_error!(
    NeedsSomeoneAtTheTerminal,
    "{what} needs someone at the terminal, and this command runs unattended ({switch} is set).",
    { what: &str, switch: &str }
);
define_cli_user_error!(
    UnattendedNeedsFlag,
    "This command runs unattended ({switch} is set) and cannot ask: pass {flag}.",
    { flag: &str, switch: &str }
);

// Public interface.
// ----------------------------------------------------------------------------

/// Whether nobody attends this process ([`UNATTENDED_ENV`], read once).
pub fn unattended() -> bool {
    #[cfg(test)]
    if let Some(forced) = tests::forced() {
        return forced;
    }
    static UNATTENDED: OnceLock<bool> = OnceLock::new();
    *UNATTENDED.get_or_init(|| {
        std::env::var_os(UNATTENDED_ENV).is_some_and(|value| !value.is_empty() && value != "0")
    })
}

/// Fails in an unattended command. Every question of this crate calls it
/// before it would wait for input, and so does a caller that opens a prompt
/// or an interactive program of its own. `what` names the question in the
/// error: `"Are you sure?"` in quotes, "The editor".
pub fn require_attended(what: &str) -> Result<(), CliError> {
    if unattended() {
        return Err(NeedsSomeoneAtTheTerminal::new(what, UNATTENDED_ENV));
    }
    Ok(())
}

/// The answer to a question that a flag can answer too: `given`, what the
/// flag was passed, or else what `ask` returns. An unattended command does
/// not ask, and fails with an error that names `flag` as written on the
/// command line (`--color`, `--sandbox, --staging or --production`).
pub fn given_or_ask<T>(
    flag: &str,
    given: Option<T>,
    ask: impl FnOnce() -> Result<T, CliError>,
) -> Result<T, CliError> {
    match given {
        Some(answer) => Ok(answer),
        None if unattended() => Err(needs_flag(flag)),
        None => ask(),
    }
}

// Internal.
// ----------------------------------------------------------------------------

pub(crate) fn needs_flag(flag: &str) -> CliError {
    UnattendedNeedsFlag::new(flag, UNATTENDED_ENV)
}

/// [`require_attended`] for the question `prompt`.
pub(crate) fn require_attended_question(prompt: &str) -> Result<(), CliError> {
    if unattended() {
        return Err(unanswerable(prompt));
    }
    Ok(())
}

/// The error of the question `prompt` in an unattended command.
pub(crate) fn unanswerable(prompt: &str) -> CliError {
    NeedsSomeoneAtTheTerminal::new(&format!("\"{prompt}\""), UNATTENDED_ENV)
}

// Tests.
// ----------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;

    use crate::CliErrorKind;

    use super::*;

    thread_local! {
        static FORCED: Cell<Option<bool>> = const { Cell::new(None) };
    }

    pub(super) fn forced() -> Option<bool> {
        FORCED.with(Cell::get)
    }

    /// Makes this thread run as an attended or an unattended command would,
    /// until the guard is dropped: the switch itself is read once per process.
    /// A test that awaits while it holds the guard needs a current-thread
    /// runtime.
    pub(crate) fn force_unattended(unattended: bool) -> impl Drop {
        struct Reset(Option<bool>);
        impl Drop for Reset {
            fn drop(&mut self) {
                FORCED.with(|forced| forced.set(self.0));
            }
        }
        Reset(FORCED.with(|forced| forced.replace(Some(unattended))))
    }

    pub(crate) fn with_unattended<T>(unattended: bool, test: impl FnOnce() -> T) -> T {
        let _forced = force_unattended(unattended);
        test()
    }

    /// Asserts that `result` is the user error an unattended command raises
    /// for `named`, a question or a flag.
    pub(crate) fn assert_unattended_failure<T: std::fmt::Debug>(
        result: Result<T, CliError>,
        named: &str,
    ) {
        let error = result.expect_err("an unattended command must not get an answer");
        assert_eq!(error.kind(), CliErrorKind::User);
        assert!(error.message().contains(named), "{}", error.message());
        assert!(
            error.message().contains(UNATTENDED_ENV),
            "{}",
            error.message()
        );
    }

    #[test]
    fn an_attended_command_may_ask() {
        with_unattended(false, || {
            assert!(require_attended("The editor").is_ok());
            assert_eq!(
                given_or_ask("--color", None, || Ok("asked")).unwrap(),
                "asked"
            );
        });
    }

    #[test]
    fn a_given_answer_is_taken_without_asking() {
        for unattended in [false, true] {
            with_unattended(unattended, || {
                let answer = given_or_ask("--color", Some("blue"), || {
                    panic!("asked although the flag was given")
                });
                assert_eq!(answer.unwrap(), "blue");
            });
        }
    }

    #[test]
    fn an_unattended_command_names_the_flag_instead_of_asking() {
        with_unattended(true, || {
            let answer =
                given_or_ask::<&str>("--color", None, || panic!("asked although nobody attends"));
            assert_unattended_failure(answer, "pass --color.");
        });
    }

    #[test]
    fn an_unattended_command_names_what_it_could_not_ask() {
        with_unattended(true, || {
            assert_unattended_failure(require_attended("The editor"), "The editor needs someone");
            assert_unattended_failure(
                require_attended_question("Are you sure?"),
                "\"Are you sure?\" needs someone",
            );
        });
    }
}
