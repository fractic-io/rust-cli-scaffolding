use std::fmt;

use strum::IntoEnumIterator;

use crate::{define_cli_error, define_cli_user_error, prompt_failure, require_attended, CliError};

define_cli_error!(SelectionError, "Selection failed.");
define_cli_user_error!(NoItemsError, "No {type_name} items to select from.", { type_name: &str });

pub trait Selectable {
    type Item;

    fn select(self) -> Result<Self::Item, CliError>;
    fn multi_select(self) -> Result<Vec<Self::Item>, CliError>;
}

impl<T: fmt::Display, Iter> Selectable for Iter
where
    Iter: IntoIterator<Item = T>,
{
    type Item = T;

    fn select(self) -> Result<T, CliError> {
        let (name, items) = selector(self)?;
        inquire::Select::new(name, items)
            .with_vim_mode(true)
            .prompt()
            .map_err(|error| prompt_failure(error, |e| SelectionError::with_debug(e)))
    }

    fn multi_select(self) -> Result<Vec<T>, CliError> {
        let (name, items) = selector(self)?;
        inquire::MultiSelect::new(name, items)
            .with_vim_mode(true)
            .prompt()
            .map_err(|error| prompt_failure(error, |e| SelectionError::with_debug(e)))
    }
}

pub trait SelectableEnum {
    type Item;
    fn select() -> Result<Self::Item, CliError>;
    fn multi_select() -> Result<Vec<Self::Item>, CliError>;
}

impl<T> SelectableEnum for T
where
    T: IntoEnumIterator + fmt::Display,
{
    type Item = T;

    fn select() -> Result<Self::Item, CliError> {
        Selectable::select(T::iter())
    }

    fn multi_select() -> Result<Vec<Self::Item>, CliError> {
        Selectable::multi_select(T::iter())
    }
}

/// The title and the items of a selector over `items`, once it is known that
/// there is something to select and someone to select it.
fn selector<T>(items: impl IntoIterator<Item = T>) -> Result<(&'static str, Vec<T>), CliError> {
    let name = get_type_name::<T>();
    let items = items.into_iter().collect::<Vec<_>>();
    if items.is_empty() {
        return Err(NoItemsError::new(name));
    }
    require_attended(&format!("The {name} selector"))?;
    Ok((name, items))
}

fn get_type_name<T>() -> &'static str {
    std::any::type_name::<T>()
        .split("::")
        .last()
        .unwrap_or_default()
}

// Tests.
// ----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use strum_macros::{Display, EnumIter};

    use crate::user_input::unattended_tests::{assert_unattended_failure, with_unattended};

    use super::*;

    #[derive(Debug, Display, EnumIter)]
    enum Flavour {
        Sweet,
        Sour,
    }

    #[test]
    fn an_unattended_command_opens_no_selector() {
        with_unattended(true, || {
            let named = "The Flavour selector";
            assert_unattended_failure(Flavour::iter().select(), named);
            assert_unattended_failure(Flavour::iter().multi_select(), named);
            assert_unattended_failure(<Flavour as SelectableEnum>::select(), named);
            assert_unattended_failure(<Flavour as SelectableEnum>::multi_select(), named);
        });
    }

    #[test]
    fn nothing_to_select_from_is_reported_before_the_missing_terminal() {
        with_unattended(true, || {
            let error = Vec::<Flavour>::new().select().unwrap_err();
            assert_eq!(error.message(), "No Flavour items to select from.");
        });
    }
}
