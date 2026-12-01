use crate::{define_cli_error, CliError, Printer, UserCancelled};
use aws_sdk_iam::{
    types::{AccessKeyMetadata, StatusType},
    Client,
};

use super::shared_config::aws_config_from_profile;

// Definitions.
// ----------------------------------------------------------------------------

define_cli_error!(IamError, "Error running AWS IAM command.");
define_cli_error!(
    IamAccessKeyLimitReached,
    "User '{username}' already has two active access keys ({key_ids}), the most IAM allows. Revoke one before creating another.",
    { username: &str, key_ids: &str }
);
define_cli_error!(
    IamAccessKeyNotFound,
    "Access key '{access_key_id}' does not belong to user '{username}'.",
    { access_key_id: &str, username: &str }
);
define_cli_error!(
    IamAccessKeyNullAfterCreate,
    "Access key returned from AWS IAM was null."
);

pub struct IamAccessKeyCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
}

/// A new access key, created next to the one it replaces.
pub struct IamAccessKeyRotation {
    pub credentials: IamAccessKeyCredentials,
    /// The user's other active key, which stays active until it is revoked.
    pub previous_access_key_id: Option<String>,
}

impl IamAccessKeyRotation {
    /// Prints the command that revokes the previous key (`revoke_command`
    /// followed by the key id), or that the user had no previous key.
    pub fn print_revoke_hint(&self, printer: &Printer, revoke_command: &str) {
        match &self.previous_access_key_id {
            None => printer.info("This was the user's first access key."),
            Some(access_key_id) => printer.warn(&format!(
                "After installing and testing the replacement, revoke the old key with:\n{revoke_command} {access_key_id}"
            )),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum KeyRotation {
    /// If max active keys is exceeded, delete the oldest key.
    DeleteOldest,
    /// If max active keys is exceeded, delete the newest key.
    DeleteNewest,
    /// Always delete all existing keys when generating a new access key.
    DeleteAll,
    /// Do not touch existing active keys. This will cause an error if the user
    /// already has the max number of active keys.
    None,
}

// Public interface.
// ----------------------------------------------------------------------------

/// Creates a fresh access key for an IAM user.
///
/// IAM supports at most 2 active keys per user. Set `rotation` to specify how
/// rotation of existing keys should be handled.
pub async fn create_access_key_for_user(
    printer: &Printer,
    profile: &str,
    region: &str,
    username: &str,
    rotation: KeyRotation,
) -> Result<IamAccessKeyCredentials, CliError> {
    let client = Client::new(&aws_config_from_profile(profile, region).await);
    create_access_key(printer, &client, username, rotation).await
}

/// The ids of the user's active access keys.
pub async fn list_active_access_keys_for_user(
    profile: &str,
    region: &str,
    username: &str,
) -> Result<Vec<String>, CliError> {
    let client = Client::new(&aws_config_from_profile(profile, region).await);
    Ok(active_key_ids(&list_access_keys(&client, username).await?).collect())
}

/// Deletes one of the user's access keys, active or not.
pub async fn delete_access_key_for_user(
    printer: &Printer,
    profile: &str,
    region: &str,
    username: &str,
    access_key_id: &str,
) -> Result<(), CliError> {
    let client = Client::new(&aws_config_from_profile(profile, region).await);
    delete_access_key(printer, &client, username, access_key_id).await
}

/// Creates a replacement access key for an IAM user and leaves the current
/// key active, so that the consumer can switch over before the old key is
/// revoked. Fails if the user already has two active keys.
///
/// Prints a caution that AWS will not show the secret again. The caller then
/// prints the credentials in the form its consumer needs, followed by
/// [`IamAccessKeyRotation::print_revoke_hint`].
pub async fn rotate_access_key_for_user(
    printer: &Printer,
    profile: &str,
    region: &str,
    username: &str,
) -> Result<IamAccessKeyRotation, CliError> {
    let client = Client::new(&aws_config_from_profile(profile, region).await);
    // Read before the key is created: once it exists, a failure would lose a
    // secret that AWS never shows again.
    let previous_access_key_id = active_key_ids(&list_access_keys(&client, username).await?).next();
    let credentials = create_access_key(printer, &client, username, KeyRotation::None).await?;
    printer.caution_box(
        "Store these credentials now. AWS will not reveal the secret again. The previous key remains active until you explicitly revoke it.",
    );
    Ok(IamAccessKeyRotation {
        credentials,
        previous_access_key_id,
    })
}

/// Deletes one of the user's access keys, after asking the operator to
/// confirm when `confirm` is set. Refuses a key id the user does not own.
pub async fn revoke_access_key_for_user(
    printer: &Printer,
    profile: &str,
    region: &str,
    username: &str,
    access_key_id: &str,
    confirm: bool,
) -> Result<(), CliError> {
    let client = Client::new(&aws_config_from_profile(profile, region).await);
    let owned = list_access_keys(&client, username)
        .await?
        .iter()
        .any(|key| key.access_key_id() == Some(access_key_id));
    if !owned {
        return Err(IamAccessKeyNotFound::new(access_key_id, username));
    }
    if confirm
        && !printer.yes_no(&format!(
            "Permanently revoke access key '{access_key_id}' of user '{username}'?"
        ))?
    {
        return Err(UserCancelled::new());
    }
    delete_access_key(printer, &client, username, access_key_id).await?;
    printer.success(&format!("Revoked access key '{access_key_id}'."));
    Ok(())
}

// Internal.
// ----------------------------------------------------------------------------

async fn create_access_key(
    printer: &Printer,
    client: &Client,
    username: &str,
    rotation: KeyRotation,
) -> Result<IamAccessKeyCredentials, CliError> {
    let mut existing_keys = list_access_keys(client, username).await?;

    // Clean up any inactive keys.
    let inactive_key_ids = existing_keys
        .iter()
        .filter(|key| key.status() == Some(&StatusType::Inactive))
        .filter_map(key_id)
        .collect::<Vec<_>>();
    for access_key_id in inactive_key_ids {
        delete_access_key(printer, client, username, &access_key_id).await?;
    }

    existing_keys = list_access_keys(client, username).await?;

    match rotation {
        KeyRotation::DeleteAll => {
            for access_key_id in existing_keys.iter().filter_map(key_id).collect::<Vec<_>>() {
                delete_access_key(printer, client, username, &access_key_id).await?;
            }
        }
        KeyRotation::DeleteOldest => {
            if existing_keys.len() >= 2 {
                if let Some(access_key_id) = pick_oldest_key(&existing_keys) {
                    delete_access_key(printer, client, username, &access_key_id).await?;
                }
            }
        }
        KeyRotation::DeleteNewest => {
            if existing_keys.len() >= 2 {
                if let Some(access_key_id) = pick_newest_key(&existing_keys) {
                    delete_access_key(printer, client, username, &access_key_id).await?;
                }
            }
        }
        KeyRotation::None => {
            if existing_keys.len() >= 2 {
                let key_ids = existing_keys.iter().filter_map(key_id).collect::<Vec<_>>();
                return Err(IamAccessKeyLimitReached::new(username, &key_ids.join(", ")));
            }
        }
    }

    let key = client
        .create_access_key()
        .user_name(username)
        .send()
        .await
        .map_err(|e| IamError::with_debug(&e))?
        .access_key
        .ok_or_else(|| IamAccessKeyNullAfterCreate::new())?;

    Ok(IamAccessKeyCredentials {
        access_key_id: key.access_key_id,
        secret_access_key: key.secret_access_key,
    })
}

// Helpers.
// ----------------------------------------------------------------------------

fn key_id(key: &AccessKeyMetadata) -> Option<String> {
    key.access_key_id().map(|v| v.to_string())
}

fn active_key_ids(keys: &[AccessKeyMetadata]) -> impl Iterator<Item = String> + '_ {
    keys.iter()
        .filter(|key| key.status() == Some(&StatusType::Active))
        .filter_map(key_id)
}

fn created_at_epoch_seconds(key: &AccessKeyMetadata) -> i64 {
    key.create_date().map(|v| v.secs()).unwrap_or(i64::MIN)
}

fn pick_oldest_key(access_keys: &[AccessKeyMetadata]) -> Option<String> {
    access_keys
        .iter()
        .min_by_key(|key| created_at_epoch_seconds(key))
        .and_then(key_id)
}

fn pick_newest_key(access_keys: &[AccessKeyMetadata]) -> Option<String> {
    access_keys
        .iter()
        .max_by_key(|key| created_at_epoch_seconds(key))
        .and_then(key_id)
}

async fn delete_access_key(
    printer: &Printer,
    client: &Client,
    username: &str,
    access_key_id: &str,
) -> Result<(), CliError> {
    printer.info(&format!(
        "Deleting access key '{}' for user '{}'...",
        access_key_id, username
    ));
    client
        .delete_access_key()
        .user_name(username)
        .access_key_id(access_key_id)
        .send()
        .await
        .map_err(|e| IamError::with_debug(&e))?;
    Ok(())
}

async fn list_access_keys(
    client: &Client,
    username: &str,
) -> Result<Vec<AccessKeyMetadata>, CliError> {
    Ok(client
        .list_access_keys()
        .user_name(username)
        .send()
        .await
        .map_err(|e| IamError::with_debug(&e))?
        .access_key_metadata)
}
