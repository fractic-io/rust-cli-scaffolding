use std::{
    net::{SocketAddr, TcpStream},
    path::Path,
    time::{Duration, Instant},
};

use crate::{define_cli_error, CliError, Executor, IOMode, Printer};
use netstat2::{AddressFamilyFlags, ProtocolFlags, ProtocolSocketInfo, TcpState};
use nix::{
    errno::Errno,
    sys::signal::{kill, Signal},
    unistd::Pid,
};

use crate::dns_query_a_record;

/// How long the processes get to let go of a port after SIGKILL.
const KILL_WAIT: Duration = Duration::from_secs(3);

// Definitions.
// ----------------------------------------------------------------------------

define_cli_error!(
    GetSocketInfoError,
    "Failed to get info on currently open sockets."
);
define_cli_error!(
    FailedToCloseSocket,
    "Failed to kill PID {pid} to free port {port}.",
    { pid: u32, port: u16 }
);
define_cli_error!(
    PortStillInUse,
    "Port {port} is still held after the processes on it were sent SIGKILL.",
    { port: u16 }
);
define_cli_error!(
    InvalidSocketAddress,
    "Failed to parse socket address: {address}.",
    { address: &str }
);
define_cli_error!(
    SocketWaitTimeout,
    "Socket did not become available within timeout of {timeout_sec}s.",
    { timeout_sec: u64 }
);

/// Which processes `kill_open_sockets_on_port` kills, and how. The default
/// kills every process with a TCP socket on the port at once.
#[derive(Debug, Default, Clone, Copy)]
pub struct KillSocketsOptions<'a> {
    /// Only processes listening on the port, not those with a connection
    /// from it.
    pub listeners_only: bool,
    /// Only processes of this name: the executable's file name, as `ps -o
    /// comm=` gives it without its directory.
    pub process_name: Option<&'a str>,
    /// Sends SIGTERM first and gives the processes this long to exit before
    /// those still on the port get SIGKILL. Without it, SIGKILL is sent at
    /// once.
    pub term_grace: Option<Duration>,
}

// Public interface.
// ----------------------------------------------------------------------------

/// Kills the processes `options` selects among those with a TCP socket on
/// local `port`, and returns whether none of them is left on it.
pub async fn kill_open_sockets_on_port(
    pr: &Printer,
    port: u16,
    options: KillSocketsOptions<'_>,
) -> Result<bool, CliError> {
    let pids = holders(port, options).await?;
    if pids.is_empty() {
        return Ok(true);
    }
    for pid in &pids {
        pr.warn(&format!(
            "WARNING: Closing existing connection on port {port} (PID: {pid})...",
        ));
    }
    if let Some(grace) = options.term_grace {
        signal(&pids, Signal::SIGTERM, port)?;
        if wait_until_released(port, options, grace).await? {
            return Ok(true);
        }
    }
    signal(&holders(port, options).await?, Signal::SIGKILL, port)?;
    wait_until_released(port, options, KILL_WAIT).await
}

/// Returns the IP address the hostname resolves to once it becomes available.
pub async fn wait_until_socket_open(
    pr: &Printer,
    hostname: &str,
    port: u16,
) -> Result<String, CliError> {
    pr.info(&format!(
        "Waiting for '{}:{}' to become available...",
        hostname, port
    ));

    let timeout_duration = Duration::from_secs(10 * 60); // 10 minutes
    let start_time = Instant::now();

    while start_time.elapsed() < timeout_duration {
        if let Some(ip) = socket_status(pr, hostname, port).await? {
            return Ok(ip);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    Err(SocketWaitTimeout::new(timeout_duration.as_secs()))
}

/// Returns the IP address the hostname resolves to if the socket is open.
pub async fn socket_status(
    pr: &Printer,
    hostname: &str,
    port: u16,
) -> Result<Option<String>, CliError> {
    let ip_addr = if is_ip_address(hostname) {
        hostname.to_string()
    } else {
        match dns_query_a_record(hostname).await {
            Ok(ip) => ip,
            Err(e) => {
                pr.warn(&format!(
                    "WARNING: Failed to resolve hostname '{}'. {}",
                    hostname,
                    e.message()
                ));
                return Ok(None);
            }
        }
    };

    let address_with_port = format!("{}:{}", ip_addr, port);
    let socket_addr: SocketAddr = address_with_port
        .parse()
        .map_err(|e| InvalidSocketAddress::with_debug(&address_with_port, &e))?;
    Ok(
        if TcpStream::connect_timeout(&socket_addr, Duration::from_secs(1)).is_ok() {
            Some(ip_addr)
        } else {
            None
        },
    )
}

// Helpers.
// ----------------------------------------------------------------------------

fn is_ip_address(address: &str) -> bool {
    address.parse::<std::net::IpAddr>().is_ok()
}

/// The processes `options` selects among those with a TCP socket on `port`.
async fn holders(port: u16, options: KillSocketsOptions<'_>) -> Result<Vec<u32>, CliError> {
    let sockets = netstat2::get_sockets_info(
        AddressFamilyFlags::IPV4 | AddressFamilyFlags::IPV6,
        ProtocolFlags::TCP,
    )
    .map_err(|e| GetSocketInfoError::with_debug(&e))?;
    let mut pids: Vec<u32> = sockets
        .into_iter()
        .filter(|s| match &s.protocol_socket_info {
            ProtocolSocketInfo::Tcp(tcp) => {
                tcp.local_port == port && (!options.listeners_only || tcp.state == TcpState::Listen)
            }
            ProtocolSocketInfo::Udp(_) => false,
        })
        .flat_map(|s| s.associated_pids)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    if let Some(name) = options.process_name {
        let mut named = Vec::with_capacity(pids.len());
        for pid in pids {
            if process_name(pid).await.as_deref() == Some(name) {
                named.push(pid);
            }
        }
        pids = named;
    }
    Ok(pids)
}

/// The executable's file name, or `None` once the process has exited.
async fn process_name(pid: u32) -> Option<String> {
    // `comm` is the executable's name on Linux and its path on macOS.
    let comm = Executor::new()
        .execute(
            "ps",
            &["-o", "comm=", "-p", &pid.to_string()],
            IOMode::Silent,
        )
        .await
        .ok()?;
    Path::new(comm.trim())
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

fn signal(pids: &[u32], signal: Signal, port: u16) -> Result<(), CliError> {
    for &pid in pids {
        let target = i32::try_from(pid)
            .map(Pid::from_raw)
            .map_err(|e| FailedToCloseSocket::with_debug(pid, port, &e))?;
        match kill(target, signal) {
            // The process exited on its own in the meantime.
            Ok(()) | Err(Errno::ESRCH) => {}
            Err(e) => return Err(FailedToCloseSocket::with_debug(pid, port, &e)),
        }
    }
    Ok(())
}

/// Whether the processes `options` selects leave `port` within `wait`.
async fn wait_until_released(
    port: u16,
    options: KillSocketsOptions<'_>,
    wait: Duration,
) -> Result<bool, CliError> {
    let deadline = Instant::now() + wait;
    loop {
        if holders(port, options).await?.is_empty() {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// Tests.
// ----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::{net::TcpListener, os::unix::process::ExitStatusExt as _};

    use tokio::process::{Child, Command};

    use super::*;

    /// A `perl` listening on a free local port, and that port.
    async fn listener() -> (Child, u16) {
        let port = TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = Command::new("perl")
            .args([
                "-MIO::Socket::INET",
                "-e",
                &format!(
                    "my $s = IO::Socket::INET->new(LocalAddr => '127.0.0.1:{port}', \
                     Listen => 1, ReuseAddr => 1) or die; sleep 60"
                ),
            ])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        wait_until_socket_open(&Printer::new(), "127.0.0.1", port)
            .await
            .unwrap();
        (child, port)
    }

    #[tokio::test]
    async fn a_listener_of_another_name_is_left_alone() {
        let (mut child, port) = listener().await;
        let options = KillSocketsOptions {
            listeners_only: true,
            process_name: Some("ssh"),
            term_grace: Some(Duration::from_secs(1)),
        };

        assert!(kill_open_sockets_on_port(&Printer::new(), port, options)
            .await
            .unwrap());
        assert!(child.try_wait().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_named_listener_is_asked_to_terminate_first() {
        let (mut child, port) = listener().await;
        let options = KillSocketsOptions {
            listeners_only: true,
            process_name: Some("perl"),
            term_grace: Some(Duration::from_secs(3)),
        };

        assert!(kill_open_sockets_on_port(&Printer::new(), port, options)
            .await
            .unwrap());
        let status = child.wait().await.unwrap();
        assert_eq!(status.signal(), Some(Signal::SIGTERM as i32));
    }
}
