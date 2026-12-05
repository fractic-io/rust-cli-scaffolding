use std::{
    collections::HashMap,
    fs,
    io::{self, Write as _},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};
use serde_yaml::Value;

use crate::{
    define_cli_error, mkdir_p, unattended,
    user_input::{needs_flag, unanswerable},
    CliError, Printer,
};

define_cli_error!(InvalidUserPreferencesFile, "Invalid user preferences file.");

#[derive(Debug)]
pub struct UserPreferences {
    preferences: PreferencesFileContent,
    preferences_path: PathBuf,
    script_name: &'static str,
    /// Whether the last save failed. The file then lacks what this process
    /// holds, so the next save writes that instead of reloading the file.
    unsaved: bool,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct PreferencesFileContent {
    #[serde(default)]
    env: HashMap<String, String>,
    #[serde(default)]
    scripts: HashMap<String, HashMap<String, Value>>,
}

impl UserPreferences {
    pub fn new(preferences_path: PathBuf, script_name: &'static str) -> Result<Self, CliError> {
        let expanded_path = if preferences_path.to_string_lossy().starts_with('~') {
            let path_str = preferences_path.to_string_lossy().to_string();
            let expanded =
                path_str.replace('~', std::env::var("HOME").unwrap_or_default().as_str());
            PathBuf::from(expanded)
        } else {
            preferences_path
        };
        let (preferences, path_after_redirects_resolved) = Self::get_preferences(expanded_path)?;

        Ok(UserPreferences {
            preferences: preferences.unwrap_or_default(),
            preferences_path: path_after_redirects_resolved,
            script_name,
            unsaved: false,
        })
    }

    fn get_preferences(
        path: PathBuf,
    ) -> Result<(Option<PreferencesFileContent>, PathBuf), CliError> {
        if path.exists() {
            let content = fs::read_to_string(&path)
                .map_err(|e| InvalidUserPreferencesFile::with_debug(&e))?;
            if content.starts_with("redirect: ") {
                Self::get_preferences(PathBuf::from(
                    content.trim_start_matches("redirect: ").trim_end(),
                ))
            } else {
                Ok((Some(Self::parse(&content)?), path))
            }
        } else {
            Ok((None, path))
        }
    }

    pub fn get_pref<T: for<'de> Deserialize<'de>>(&self, key: &str) -> Option<T> {
        self.preferences
            .scripts
            .get(self.script_name)
            .and_then(|script_config| script_config.get(key))
            .and_then(|value| serde_yaml::from_value(value.clone()).ok())
    }

    /// Saves `value` under `key`, or forgets the key when `value` is `None`.
    /// Other CLIs may save to the same file at the same time, so the save
    /// changes only this key in the file as it is now.
    pub fn set_pref<T: Serialize>(&mut self, key: &str, value: Option<T>) -> Result<(), CliError> {
        if let Some(parent) = self.preferences_path.parent() {
            mkdir_p(parent)?;
        }
        let _lock = self.lock();
        if !self.unsaved {
            if let Ok(content) = fs::read_to_string(&self.preferences_path) {
                self.preferences = Self::parse(&content)?;
            }
        }

        if let Some(value) = value {
            self.preferences
                .scripts
                .entry(self.script_name.to_owned())
                .or_default()
                .insert(
                    key.to_string(),
                    serde_yaml::to_value(value).expect("failed to serialize value"),
                );
        } else {
            if let Some(script_config) = self.preferences.scripts.get_mut(self.script_name) {
                script_config.remove(key);
                if script_config.is_empty() {
                    self.preferences.scripts.remove(self.script_name);
                }
            }
        }

        self.unsaved = match serde_yaml::to_string(&self.preferences) {
            Ok(yaml) => self.replace_file(&yaml).is_err(),
            Err(_) => true,
        };
        Ok(())
    }

    /// Asks a question whose last answer is remembered under `key` and
    /// offered as the default. An unattended command takes the remembered
    /// answer without asking, and fails when there is none.
    pub fn ask_pref(&mut self, key: &str, prompt: &str) -> Result<Option<String>, CliError> {
        self.answer_pref(key, prompt, None)
    }

    /// [`ask_pref`](Self::ask_pref) for a question that a flag answers too.
    /// When `flag` was passed, its value `given` is taken and remembered
    /// without asking. An unattended command that has neither that nor a
    /// remembered answer fails with an error that names `flag`.
    pub fn given_or_ask_pref(
        &mut self,
        flag: &str,
        given: Option<String>,
        key: &str,
        prompt: &str,
    ) -> Result<Option<String>, CliError> {
        self.answer_pref(key, prompt, Some((flag, given)))
    }

    fn parse(content: &str) -> Result<PreferencesFileContent, CliError> {
        serde_yaml::from_str(content).map_err(|e| InvalidUserPreferencesFile::with_debug(&e))
    }

    /// Holds other processes' saves off until dropped. `None` when the lock
    /// cannot be taken; the save then goes ahead unguarded.
    fn lock(&self) -> Option<fs::File> {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.sibling("lock"))
            .ok()?;
        file.lock().ok()?;
        Some(file)
    }

    /// Writes a file next to the preferences and renames it over them, so that
    /// a CLI starting meanwhile reads the old file or the new one, never a
    /// half-written one. The new file takes the old one's permissions. Where
    /// no file can be created next to them, the preferences are written in
    /// place.
    fn replace_file(&self, content: &str) -> io::Result<()> {
        let target = self.target();
        let temporary = self.sibling(&format!("{}.tmp", std::process::id()));
        let replaced = fs::write(&temporary, content)
            .and_then(|()| match fs::metadata(&target) {
                Ok(existing) => fs::set_permissions(&temporary, existing.permissions()),
                Err(_) => Ok(()),
            })
            .and_then(|()| fs::rename(&temporary, &target));
        if replaced.is_err() {
            let _ = fs::remove_file(&temporary);
            return fs::write(&target, content);
        }
        Ok(())
    }

    /// The file the preferences are in: the target of a symlink, which a
    /// rename would replace instead of writing through.
    fn target(&self) -> PathBuf {
        fs::canonicalize(&self.preferences_path).unwrap_or_else(|_| self.preferences_path.clone())
    }

    /// `<preferences file>.<suffix>`, next to it.
    fn sibling(&self, suffix: &str) -> PathBuf {
        let mut name = self.target().into_os_string();
        name.push(".");
        name.push(suffix);
        PathBuf::from(name)
    }

    fn answer_pref(
        &mut self,
        key: &str,
        prompt: &str,
        flag: Option<(&str, Option<String>)>,
    ) -> Result<Option<String>, CliError> {
        let remembered = self.get_pref::<String>(key);
        let flag = match flag {
            Some((_, Some(given))) => {
                if remembered.as_ref() != Some(&given) {
                    self.set_pref(key, Some(&given))?;
                }
                return Ok(Some(given));
            }
            Some((flag, None)) => Some(flag),
            None => None,
        };
        if unattended() {
            return match (remembered, flag) {
                (Some(remembered), _) => {
                    Printer::new().info(&format!("{prompt}: {remembered} (remembered)"));
                    Ok(Some(remembered))
                }
                (None, Some(flag)) => Err(needs_flag(flag)),
                (None, None) => Err(unanswerable(prompt)),
            };
        }

        Printer::new().input_required(prompt);
        if let Some(ref remembered) = remembered {
            print!("{} [{}]: ", prompt, remembered);
        } else {
            print!("{}: ", prompt);
        }
        io::stdout().flush().unwrap();

        let mut input = String::new();
        io::stdin().read_line(&mut input).unwrap();
        match input.trim() {
            "" if remembered.is_some() => Ok(remembered),
            "" => {
                self.set_pref(key, None::<String>)?;
                Ok(None)
            }
            input => {
                self.set_pref(key, Some(input))?;
                Ok(Some(input.to_string()))
            }
        }
    }

    pub fn env_overrides(&self) -> &HashMap<String, String> {
        &self.preferences.env
    }
}

// Tests.
// ----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use crate::user_input::unattended_tests::{assert_unattended_failure, with_unattended};

    use super::*;

    const KEY: &str = "sandbox_account_id";
    const PROMPT: &str = "Sandbox account ID";
    const FLAG: &str = "--sandbox-account-id";

    /// Preferences in a file of their own, with `remembered` saved under `KEY`.
    fn preferences(remembered: Option<&str>) -> (tempfile::TempDir, UserPreferences) {
        let dir = tempfile::tempdir().unwrap();
        let mut preferences = UserPreferences::new(dir.path().join("cli.yaml"), "test").unwrap();
        preferences.set_pref(KEY, remembered).unwrap();
        (dir, preferences)
    }

    fn reloaded(dir: &tempfile::TempDir) -> Option<String> {
        UserPreferences::new(dir.path().join("cli.yaml"), "test")
            .unwrap()
            .get_pref(KEY)
    }

    #[test]
    fn a_save_keeps_what_another_cli_saved_since_this_one_started() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cli.yaml");
        let mut first = UserPreferences::new(path.clone(), "first").unwrap();
        let mut second = UserPreferences::new(path.clone(), "second").unwrap();
        first.set_pref(KEY, Some("111111111111")).unwrap();
        second.set_pref(KEY, Some("222222222222")).unwrap();
        first.set_pref("other", Some("kept")).unwrap();

        let reloaded = |script| {
            let preferences = UserPreferences::new(path.clone(), script).unwrap();
            (
                preferences.get_pref::<String>(KEY),
                preferences.get_pref::<String>("other"),
            )
        };
        assert_eq!(
            reloaded("first"),
            (Some("111111111111".into()), Some("kept".into()))
        );
        assert_eq!(reloaded("second"), (Some("222222222222".into()), None));
    }

    #[cfg(unix)]
    #[test]
    fn a_save_writes_through_a_symlink_and_keeps_the_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt as _};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("synced.yaml");
        fs::write(&file, "").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("cli.yaml");
        symlink(&file, &link).unwrap();

        UserPreferences::new(link.clone(), "test")
            .unwrap()
            .set_pref(KEY, Some("111111111111"))
            .unwrap();

        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(reloaded(&dir), Some("111111111111".into()));
    }

    #[cfg(unix)]
    #[test]
    fn a_save_where_the_directory_is_read_only_writes_in_place() {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, mut preferences) = preferences(Some("111111111111"));
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let saved = preferences.set_pref(KEY, Some("222222222222"));
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();

        saved.unwrap();
        assert_eq!(reloaded(&dir), Some("222222222222".into()));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_save_is_written_with_the_next_one() {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, mut preferences) = preferences(None);
        let file = dir.path().join("cli.yaml");
        let mode = |path: &std::path::Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(&file, 0o444);
        mode(dir.path(), 0o555);
        preferences.set_pref(KEY, Some("111111111111")).unwrap();
        mode(dir.path(), 0o755);
        mode(&file, 0o644);
        preferences.set_pref("other", Some("kept")).unwrap();

        let reloaded = UserPreferences::new(file, "test").unwrap();
        assert_eq!(
            reloaded.get_pref::<String>(KEY),
            Some("111111111111".into())
        );
        assert_eq!(reloaded.get_pref::<String>("other"), Some("kept".into()));
    }

    #[test]
    fn an_unattended_command_takes_the_remembered_answer() {
        with_unattended(true, || {
            let (_dir, mut preferences) = preferences(Some("123456789012"));
            let expected = Some("123456789012".to_string());
            assert_eq!(preferences.ask_pref(KEY, PROMPT).unwrap(), expected);
            assert_eq!(
                preferences
                    .given_or_ask_pref(FLAG, None, KEY, PROMPT)
                    .unwrap(),
                expected
            );
        });
    }

    #[test]
    fn an_unattended_command_with_nothing_remembered_names_the_question_or_its_flag() {
        with_unattended(true, || {
            let (_dir, mut preferences) = preferences(None);
            assert_unattended_failure(preferences.ask_pref(KEY, PROMPT), "\"Sandbox account ID\"");
            assert_unattended_failure(
                preferences.given_or_ask_pref(FLAG, None, KEY, PROMPT),
                "pass --sandbox-account-id.",
            );
        });
    }

    #[test]
    fn a_given_answer_is_taken_and_remembered_without_asking() {
        for unattended in [false, true] {
            with_unattended(unattended, || {
                let (dir, mut preferences) = preferences(Some("123456789012"));
                let given = Some("210987654321".to_string());
                assert_eq!(
                    preferences
                        .given_or_ask_pref(FLAG, given.clone(), KEY, PROMPT)
                        .unwrap(),
                    given
                );
                assert_eq!(reloaded(&dir), given);
            });
        }
    }
}
