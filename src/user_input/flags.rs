use crate::{define_cli_user_error, CliError};

// Definitions.
// ----------------------------------------------------------------------------

define_cli_user_error!(
    ExclusiveFlags,
    "Pass only one of {flags}.",
    { flags: &str }
);

// Public interface.
// ----------------------------------------------------------------------------

/// The value of the one flag that was passed, or `None` when none was. Each
/// item of `passed` is a flag's value, `Some` when that flag was passed. When
/// several were, fails with an error that names `flags`, written as on the
/// command line (`--sandbox, --staging or --production`).
///
/// A clap group excludes its flags only among those written at one level of
/// the command line, so two global flags of one group both pass when one
/// stands before a subcommand and the other after it.
pub(crate) fn exclusive_flag<T>(
    flags: &str,
    passed: impl IntoIterator<Item = Option<T>>,
) -> Result<Option<T>, CliError> {
    let mut passed = passed.into_iter().flatten();
    let first = passed.next();
    if passed.next().is_some() {
        return Err(ExclusiveFlags::new(flags));
    }
    Ok(first)
}
