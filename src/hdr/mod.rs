//! The crate's public interface, reached at the crate root. Every `pub` item
//! of the modules below is part of it, so a helper that is not for clients is
//! `pub(crate)`. `define_cli_error!`, `define_cli_user_error!` and
//! `define_parameterized_string!` are exported at the root by
//! `#[macro_export]`.

pub use crate::cli_error::*;
pub use crate::common_entities::*;
pub use crate::config::*;
pub use crate::files::*;
pub use crate::general::*;
pub use crate::processing::*;
pub use crate::tty::*;
pub use crate::user_input::*;

// Feature `aws-base`, and one `aws-<service>` feature per service.
#[cfg(feature = "aws-base")]
pub use crate::aws::*;
#[cfg(feature = "docker")]
pub use crate::docker::*;
#[cfg(feature = "flutter")]
pub use crate::flutter::*;
#[cfg(feature = "git")]
pub use crate::git::*;
#[cfg(feature = "image")]
pub use crate::image::*;
#[cfg(feature = "networking")]
pub use crate::networking::*;
