use crate::{
    define_cli_error, define_cli_user_error, unattended, AnnotatableResult as _, CliError,
    CriticalError, ExecuteOptions, Executor, IOError, IOMode, InvalidUTF8, Printer,
};
use chrono::{Datelike, Local, NaiveDate, NaiveTime};
use nix::unistd;
use openssh::{ForwardType, KnownHosts, Session, SessionBuilder};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

use crate::{
    kill_open_sockets_on_port, wait_until_socket_open, KillSocketsOptions, PortStillInUse,
};

/// How often every connection asks the server for an answer. After three
/// unanswered requests the connection ends, so that a command whose route
/// died fails instead of hanging.
const SERVER_ALIVE_INTERVAL: Duration = Duration::from_secs(30);

define_cli_error!(
    InvalidSshRequest,
    "Failed to send SSH request: {details}.",
    { details: &str }
);
define_cli_error!(
    SshWaitTimeout,
    "SSH server did not become available within timeout of {timeout_sec}s.",
    { timeout_sec: u64 }
);
define_cli_user_error!(
    SshAgentMissing,
    "No SSH agent to cache the identity in: SSH_AUTH_SOCK is not set."
);
define_cli_error!(
    SshConnectionError,
    "Failed to establish a connection to the SSH server."
);
define_cli_error!(
    SshHostKeyRefused,
    "SSH host key for '{hostname}' does not match known hosts file '{known_hosts_file}'.",
    { hostname: &str, known_hosts_file: &str }
);
define_cli_error!(
    SshPortForwardError,
    "Failed to forward local port {local_port} to remote port {remote_port}.",
    { local_port: u16, remote_port: u16 }
);
define_cli_error!(
    SshfsPermissionError,
    "User does not have write permissions to the local path: {path}.",
    { path: &str }
);

#[derive(Debug)]
pub enum PortForward {
    ToLocal,
    ToRemote,
}

impl From<PortForward> for ForwardType {
    fn from(pf: PortForward) -> ForwardType {
        match pf {
            PortForward::ToLocal => ForwardType::Local,
            PortForward::ToRemote => ForwardType::Remote,
        }
    }
}

pub struct PortForwardHandle {
    _session: Session,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SshConnectOptions<'a> {
    pub port: Option<u16>,
    pub identity_file: Option<&'a PathBuf>,
    pub known_hosts_file: Option<&'a PathBuf>,
    /// The name, without spaces, that the host's key is stored and looked up
    /// under in the known-hosts file, in place of the host and port: for a
    /// host whose address changes, or a local port that forwards to different
    /// hosts over time.
    pub host_key_alias: Option<&'a str>,
    pub host_key_check: HostKeyCheck,
    pub connect_timeout: Option<Duration>,
}

/// Which host keys a connection accepts.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyCheck {
    /// The key in the known-hosts file, or any key of a host the file does
    /// not know yet, which is then added to it.
    #[default]
    AcceptNew,
    /// Only the key in the known-hosts file: for a key the caller pins by
    /// writing the file itself.
    Strict,
}

impl HostKeyCheck {
    fn ssh_option(self) -> &'static str {
        match self {
            HostKeyCheck::AcceptNew => "StrictHostKeyChecking=accept-new",
            HostKeyCheck::Strict => "StrictHostKeyChecking=yes",
        }
    }
}

impl From<HostKeyCheck> for KnownHosts {
    fn from(check: HostKeyCheck) -> KnownHosts {
        match check {
            HostKeyCheck::AcceptNew => KnownHosts::Add,
            HostKeyCheck::Strict => KnownHosts::Strict,
        }
    }
}

impl<'a> SshConnectOptions<'a> {
    pub fn port_or_default(&self) -> u16 {
        self.port.unwrap_or(22)
    }

    pub fn identity_file_or_default(&self) -> String {
        self.identity_file
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "~/.ssh/id_rsa".to_string())
    }

    pub fn known_hosts_file_or_default(&self) -> String {
        self.known_hosts_file
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "~/.ssh/known_hosts".to_string())
    }

    pub fn connect_timeout_or_default(&self) -> Duration {
        self.connect_timeout.unwrap_or(Duration::from_secs(10))
    }

    /// These options as `-o` arguments, which `ssh`, `scp` and `sshfs` all
    /// accept, with what every connection of this module uses: a changed host
    /// key refused, and the keepalive. A given key is the only one offered;
    /// without one, the agent's keys are offered too. For a command the caller
    /// runs itself, such as `ssh -N -L` or the `-e` of sshuttle.
    pub fn ssh_options(&self) -> Vec<String> {
        let mut options = vec![
            format!("Port={}", self.port_or_default()),
            format!("IdentityFile={}", self.identity_file_or_default()),
            format!("UserKnownHostsFile={}", self.known_hosts_file_or_default()),
            self.host_key_check.ssh_option().to_string(),
            format!(
                "ConnectTimeout={}",
                self.connect_timeout_or_default().as_secs()
            ),
            format!("ServerAliveInterval={}", SERVER_ALIVE_INTERVAL.as_secs()),
        ];
        if let Some(alias) = self.host_key_alias {
            options.push(format!("HostKeyAlias={alias}"));
        }
        if self.identity_file.is_some() {
            options.push("IdentitiesOnly=yes".to_string());
        }
        options
            .into_iter()
            .flat_map(|option| ["-o".to_string(), option])
            .collect()
    }
}

#[derive(Debug, Default)]
pub struct SshAttachOptions<'a> {
    pub command: Option<&'a str>,
    pub inactivity_timeout: Option<Duration>,
    /// Extra arguments for `ssh`, inserted before the destination (for example
    /// a `-R` forward that should live as long as the interactive session).
    pub ssh_args: &'a [String],
}

#[derive(Debug, Clone, Copy)]
pub enum SshCacheTtl {
    /// Cache identity for a specific duration.
    For(Duration),
    /// Cache identity until a given local time-of-day.
    Until(NaiveTime),
    /// Cache identity until 4AM.
    UntilEOD,
}

/// Returns the IP address the hostname resolves to once it becomes available.
pub async fn wait_until_ssh_available<'a>(
    pr: &mut Printer,
    user: &str,
    hostname: &str,
    connect_options: Option<SshConnectOptions<'a>>,
) -> Result<String, CliError> {
    let port = connect_options
        .as_ref()
        .and_then(|co| co.port)
        .unwrap_or(22);
    let known_hosts_file = connect_options
        .unwrap_or_default()
        .known_hosts_file_or_default();

    // First, wait for socket to be open.
    let ip = wait_until_socket_open(pr, hostname, port).await?;

    // Next, wait for SSH server to be available.
    let timeout_duration = Duration::from_secs(10 * 60); // 10 minutes
    let start_time = Instant::now();
    pr.with_status_bar(|mut status_bar| async move {
        let mut last_error = None;
        while start_time.elapsed() < timeout_duration {
            match ssh_exec_command(user, hostname, connect_options, "echo", &["Connected."]).await {
                Ok(_) => {
                    status_bar.important("Connected.");
                    return Ok(ip);
                }
                Err(e) if is_host_key_refused(&e) => {
                    return Err(SshHostKeyRefused::with_debug(
                        hostname,
                        &known_hosts_file,
                        &e,
                    ));
                }
                Err(e) => {
                    status_bar.info(&format!("{}; {}", e.message(), "Retrying..."));
                    last_error = Some(e);
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
        Err(SshWaitTimeout::with_debug(
            timeout_duration.as_secs(),
            &last_error,
        ))
    })
    .await
}

/// Whether ssh refused the host's key: a changed key, or under
/// `HostKeyCheck::Strict` one the known-hosts file does not hold. Waiting
/// does not change either.
fn is_host_key_refused(error: &CliError) -> bool {
    error
        .debug()
        .map(|debug| stderr_indicates_host_key_refused(debug))
        .unwrap_or(false)
}

fn stderr_indicates_host_key_refused(stderr: &str) -> bool {
    let stderr = stderr.to_lowercase();
    stderr.contains("host key verification failed")
        || stderr.contains("remote host identification has changed")
        || stderr.contains("host key for")
            && stderr.contains("has changed")
            && stderr.contains("strict checking")
}

/// The port forwarding remains active until the returned PortForwardHandle is dropped.
/// The forwarded port listens on loopback only, so only the machine it is opened on
/// can connect to it.
#[allow(
    clippy::too_many_arguments,
    reason = "an options struct would change this public signature for every caller"
)]
pub async fn forward_port<'a>(
    pr: &Printer,
    user: &str,
    hostname: &str,
    connect_options: Option<SshConnectOptions<'a>>,
    direction: PortForward,
    local_port: u16,
    remote_port: u16,
    force_close_existing: bool,
) -> Result<PortForwardHandle, CliError> {
    match direction {
        PortForward::ToLocal => pr.info(&format!(
            "Forwarding '{}:{}' to localhost:{}...",
            hostname, remote_port, local_port
        )),
        PortForward::ToRemote => pr.info(&format!(
            "Forwarding localhost:{} to '{}:{}'...",
            local_port, hostname, remote_port
        )),
    }

    if force_close_existing
        && !kill_open_sockets_on_port(pr, local_port, KillSocketsOptions::default()).await?
    {
        return Err(PortStillInUse::new(local_port));
    }

    let session = connect(user, hostname, connect_options).await?;

    session
        .request_port_forward(
            direction,
            (
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                local_port,
            ),
            (
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                remote_port,
            ),
        )
        .await
        .map_err(|e| SshPortForwardError::with_debug(local_port, remote_port, &e))?;

    Ok(PortForwardHandle { _session: session })
}

/// Adds `identity_file` to the SSH agent that `SSH_AUTH_SOCK` names for
/// `ttl`, asking for its passphrase on the terminal unless the agent already
/// holds the key. An unattended command adds a key without a passphrase and
/// fails on one that has one.
pub async fn ssh_cache_identity(
    pr: &Printer,
    ex: &Executor,
    identity_file: &Path,
    ttl: SshCacheTtl,
) -> Result<(), CliError> {
    fn duration_until_time_of_day(target: NaiveTime) -> Duration {
        let now = Local::now();
        let today_date = NaiveDate::from_ymd_opt(now.year(), now.month(), now.day())
            .expect("valid current date");
        let today_target = today_date.and_time(target);
        let now_naive = now.naive_local();

        let delta = if today_target > now_naive {
            today_target - now_naive
        } else {
            let tomorrow_date = today_date.succ_opt().expect("valid next day");
            let tomorrow_target = tomorrow_date.and_time(target);
            tomorrow_target - now_naive
        };

        // Ensure non-zero positive duration.
        delta
            .to_std()
            .unwrap_or_else(|_| Duration::from_secs(1))
            .max(Duration::from_secs(1))
    }

    let ttl = match ttl {
        SshCacheTtl::For(d) => d,
        SshCacheTtl::Until(time_of_day) => duration_until_time_of_day(time_of_day),
        SshCacheTtl::UntilEOD => duration_until_time_of_day(
            NaiveTime::from_hms_opt(4, 0, 0).expect("hardcoded NaiveTime should be valid"),
        ),
    };
    if std::env::var_os("SSH_AUTH_SOCK").is_none_or(|sock| sock.is_empty()) {
        return Err(SshAgentMissing::new());
    }

    let existing_cached_identities = ex
        .execute("ssh-add", &["-l"], IOMode::Silent)
        .await
        // NOTE: 'ssh-add -l' returns error code 1 if the agent has no
        // identities, so just treat an error as empty.
        .unwrap_or_default();
    let search_query = ex
        .execute(
            "ssh-keygen",
            &["-lf", &identity_file.display().to_string()],
            IOMode::Silent,
        )
        .await?;
    let search_query_sha_component = search_query.split_whitespace().nth(1).ok_or_else(|| {
        CriticalError::new(&format!(
            "could not find SHA component of ssh-keygen spec: '{}'.",
            search_query
        ))
    })?;

    if !existing_cached_identities.contains(search_query_sha_component) {
        pr.info(&format!(
            "Caching SSH identity file '{}'...",
            identity_file.display()
        ));
        let ttl = ttl.as_secs().to_string();
        let identity_file = identity_file.display().to_string();
        let add = ["-t", ttl.as_str(), identity_file.as_str()];
        if unattended() {
            // An askpass program that fails stands in for the terminal: a key
            // without a passphrase is added, and one with a passphrase fails
            // at once instead of asking.
            ex.execute_with_options(
                "ssh-add",
                &add,
                IOMode::Silent,
                ExecuteOptions {
                    env: Some(vec![
                        ("SSH_ASKPASS".to_string(), "false".to_string()),
                        ("SSH_ASKPASS_REQUIRE".to_string(), "force".to_string()),
                    ]),
                    ..Default::default()
                },
            )
            .await
            .annotate("This command runs unattended, so a passphrase cannot be asked for.")?;
        } else {
            pr.input_required("Enter SSH passphrase...");
            ex.execute("ssh-add", &add, IOMode::Attach).await?;
        }
    }
    Ok(())
}

/// Identity must be cached before calling this function.
pub async fn ssh_exec_command<'a>(
    user: &str,
    hostname: &str,
    connect_options: Option<SshConnectOptions<'a>>,
    program: &str,
    args: &[&str],
) -> Result<String, CliError> {
    let session = connect(user, hostname, connect_options).await?;
    let out = session
        .command(program)
        .args(args)
        .output()
        .await
        .map_err(|e| SshConnectionError::with_debug(&e))?;

    String::from_utf8(out.stdout).map_err(|e| InvalidUTF8::with_debug(&e))
}

pub async fn ssh_attach<'a>(
    ex: &Executor,
    user: &str,
    hostname: &str,
    connect_options: Option<SshConnectOptions<'a>>,
    attach_options: Option<SshAttachOptions<'_>>,
) -> Result<(), CliError> {
    let attach_opt = attach_options.unwrap_or_default();
    let address = format!("{}@{}", user, hostname);

    let command = match (attach_opt.inactivity_timeout, attach_opt.command) {
        (Some(timeout), Some(command)) => {
            format!(
                "exec $SHELL -lic 'timeout {}s {}'",
                timeout.as_secs(),
                command
            )
        }
        (Some(timeout), None) => format!("export TMOUT={}; exec $SHELL -l", timeout.as_secs()),
        (None, Some(command)) => {
            format!("exec $SHELL -lic '{}'", command)
        }
        (None, None) => "exec $SHELL -l".to_string(),
    };

    let options = connect_options.unwrap_or_default().ssh_options();
    let mut args: Vec<&str> = options.iter().map(String::as_str).collect();
    args.extend(attach_opt.ssh_args.iter().map(String::as_str));
    args.extend(["-t", &address, &command]);

    ex.execute("ssh", &args, IOMode::Attach).await?;
    Ok(())
}

pub async fn sshfs<'a>(
    ex: &mut Executor,
    remote_path: &str,
    local_path: &str,
    connect_options: Option<SshConnectOptions<'a>>,
    sudo_fallback: bool,
) -> Result<(), CliError> {
    let options = connect_options.unwrap_or_default().ssh_options();

    let user_has_write_permissions = match fs::metadata(local_path) {
        Ok(meta) => {
            let uid = meta.uid();
            let mode = meta.mode();
            let mine = uid == unistd::geteuid().as_raw();
            let write = mode & 0o200 != 0;
            mine && write
        }
        _ => false,
    };

    let common_args = {
        let mut args = vec!["-f"]; // Foreground.
        args.extend(options.iter().map(String::as_str));
        if cfg!(target_os = "macos") {
            // Prevent .DS_Store & ._* files:
            args.extend_from_slice(&["-o", "noappledouble"]);
        }
        args
    };

    if user_has_write_permissions {
        // Run as local user.
        let mut args = vec![];
        args.extend_from_slice(&common_args);
        args.extend_from_slice(&["-o", "idmap=user", remote_path, local_path]);
        ex.execute_background("sshfs", &args, None).await?;
        Ok(())
    } else if sudo_fallback {
        // Run as root, but mount as local user.
        let user_override = format!(
            "uid={},gid={}",
            unistd::geteuid().as_raw(),
            unistd::getegid().as_raw()
        );
        let mut args = vec!["sshfs"];
        args.extend_from_slice(&common_args);
        args.extend_from_slice(&[
            "-o",
            "allow_other",
            "-o",
            &user_override,
            remote_path,
            local_path,
        ]);
        ex.execute_background("sudo", &args, None).await?;
        Ok(())
    } else {
        Err(SshfsPermissionError::new(local_path))
    }
}

/// An SSH master connection through the `openssh` crate, set up like the
/// `ssh` commands of `SshConnectOptions::ssh_options`.
async fn connect(
    user: &str,
    hostname: &str,
    connect_options: Option<SshConnectOptions<'_>>,
) -> Result<Session, CliError> {
    let connect_opt = connect_options.unwrap_or_default();
    let mut builder = SessionBuilder::default();
    builder
        .known_hosts_check(connect_opt.host_key_check.into())
        .keyfile(connect_opt.identity_file_or_default())
        .user_known_hosts_file(connect_opt.known_hosts_file_or_default())
        .connect_timeout(connect_opt.connect_timeout_or_default())
        .server_alive_interval(SERVER_ALIVE_INTERVAL);
    let _config = match connect_opt.host_key_alias {
        Some(alias) => {
            let config = host_key_alias_config(hostname, alias)?;
            builder.config_file(config.path());
            Some(config)
        }
        None => None,
    };
    builder
        .connect(format!(
            "ssh://{}@{}:{}",
            user,
            hostname,
            connect_opt.port_or_default()
        ))
        .await
        .map_err(|e| SshConnectionError::with_debug(&e))
}

/// An ssh configuration file that sets `HostKeyAlias` for `hostname` and then
/// reads the files ssh reads without `-F`
/// (`_/fragile/openssh_host_key_alias.md`).
fn host_key_alias_config(hostname: &str, alias: &str) -> Result<NamedTempFile, CliError> {
    let mut config = NamedTempFile::new().map_err(|e| IOError::with_debug(&e))?;
    write!(config, "{}", host_key_alias_config_text(hostname, alias))
        .map_err(|e| IOError::with_debug(&e))?;
    Ok(config)
}

fn host_key_alias_config_text(hostname: &str, alias: &str) -> String {
    // The first value ssh obtains for an option is the one it uses. A
    // `ProxyJump` hop is an ssh of its own that reads this file too, so the
    // alias is set for `hostname` only, and `Match all` ends that block.
    format!(
        "Host {hostname}\n  HostKeyAlias {alias}\nMatch all\n\
         Include ~/.ssh/config\nInclude /etc/ssh/ssh_config\n"
    )
}

#[cfg(test)]
mod tests {
    use super::{
        host_key_alias_config_text, stderr_indicates_host_key_refused, HostKeyCheck,
        SshConnectOptions,
    };
    use std::path::PathBuf;
    use std::time::Duration;

    #[test]
    fn ssh_options_are_o_pairs_with_the_keepalive() {
        let key = PathBuf::from("/keys/id");
        let known_hosts = PathBuf::from("/keys/known_hosts");
        let options = SshConnectOptions {
            port: Some(2282),
            identity_file: Some(&key),
            known_hosts_file: Some(&known_hosts),
            host_key_alias: None,
            host_key_check: HostKeyCheck::AcceptNew,
            connect_timeout: Some(Duration::from_secs(2)),
        }
        .ssh_options();

        assert!(options.chunks(2).all(|pair| pair[0] == "-o"));
        let values: Vec<&str> = options
            .iter()
            .skip(1)
            .step_by(2)
            .map(String::as_str)
            .collect();
        assert_eq!(
            values,
            [
                "Port=2282",
                "IdentityFile=/keys/id",
                "UserKnownHostsFile=/keys/known_hosts",
                "StrictHostKeyChecking=accept-new",
                "ConnectTimeout=2",
                "ServerAliveInterval=30",
                "IdentitiesOnly=yes",
            ]
        );
    }

    #[test]
    fn a_pinned_alias_is_checked_strictly() {
        let options = SshConnectOptions {
            host_key_alias: Some("router"),
            host_key_check: HostKeyCheck::Strict,
            ..Default::default()
        }
        .ssh_options();

        assert!(options.contains(&"HostKeyAlias=router".to_string()));
        assert!(options.contains(&"StrictHostKeyChecking=yes".to_string()));
        assert!(!options.contains(&"StrictHostKeyChecking=accept-new".to_string()));
    }

    #[test]
    fn the_alias_config_sets_the_alias_for_the_host_before_the_default_files() {
        let config = host_key_alias_config_text("10.0.0.7", "au");

        assert_eq!(
            config,
            "Host 10.0.0.7\n  HostKeyAlias au\nMatch all\n\
             Include ~/.ssh/config\nInclude /etc/ssh/ssh_config\n"
        );
    }

    #[test]
    fn ssh_options_without_a_key_leave_the_agents_keys_on_offer() {
        let options = SshConnectOptions::default().ssh_options();

        assert!(options.contains(&"IdentityFile=~/.ssh/id_rsa".to_string()));
        assert!(!options.contains(&"IdentitiesOnly=yes".to_string()));
    }

    #[test]
    fn host_key_changed_error_is_terminal() {
        let stderr = r#"
@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@
@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @
@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@
Host key for [localhost]:45678 has changed and you have requested strict checking.
Host key verification failed.
"#;

        assert!(stderr_indicates_host_key_refused(stderr));
    }

    #[test]
    fn an_unknown_key_under_strict_checking_is_terminal() {
        let stderr = "No ED25519 host key is known for router and you have requested \
                      strict checking.\nHost key verification failed.\n";

        assert!(stderr_indicates_host_key_refused(stderr));
    }

    #[test]
    fn ordinary_connection_failures_are_not_host_key_changes() {
        assert!(!stderr_indicates_host_key_refused(
            "ssh: connect to host localhost port 45678: Connection refused"
        ));
        assert!(!stderr_indicates_host_key_refused(
            "localhost: Permission denied (publickey)."
        ));
    }
}
