//! On-demand AWS SSM port forwarding (local port → EC2 → MariaDB).
//!
//! The tunnel is opened by the first DB call, reused while calls keep coming and
//! closed after an idle period. When it dies (EC2 reboot, SSM session timeout,
//! network change) the next call simply opens a new one, so the MCP client never
//! has to reconnect. Mirrors now-hacked `server/src/tunnel.ts`, but drives the aws
//! CLI instead of the AWS SDK.

use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::time::{Duration, Instant};

use regex::Regex;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::net::TcpStream;
use tokio::process::Child;
use tokio::sync::Mutex;

use crate::config::MariadbConfig;
use crate::error::ToolError;
use crate::process::{command, run_with_timeout};

const READY_LINE: &str = "Waiting for connections";
/// Fallback readiness probe for plugin versions that print something else.
const PROBE_AFTER: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(300);
const REAPER_INTERVAL: Duration = Duration::from_secs(30);
const STDERR_TAIL_CHARS: usize = 800;
const KILL_TIMEOUT: Duration = Duration::from_secs(10);
const TERMINATE_TIMEOUT: Duration = Duration::from_secs(30);

static SESSION_ID: LazyLock<Regex> = LazyLock::new(|| {
    // Literal pattern; it cannot fail to compile.
    Regex::new(r"(?i)session\s*id:?\s+(\S+)").expect("valid regex")
});

/// `aws ssm start-session` arguments for remote-host port forwarding.
pub fn start_session_args(config: &MariadbConfig, local_port: u16) -> Vec<String> {
    vec![
        "ssm".to_owned(),
        "start-session".to_owned(),
        "--region".to_owned(),
        config.region.clone(),
        "--target".to_owned(),
        config.target_instance.clone(),
        "--document-name".to_owned(),
        "AWS-StartPortForwardingSessionToRemoteHost".to_owned(),
        "--parameters".to_owned(),
        format!(
            "host={},portNumber={},localPortNumber={local_port}",
            config.remote_host, config.remote_port
        ),
    ]
}

/// Session id from a CLI/plugin line such as `Starting session with SessionId: x`
/// or `Port 1234 opened for sessionId x.`
pub fn parse_session_id(line: &str) -> Option<String> {
    SESSION_ID
        .captures(line)
        .map(|c| c[1].trim_end_matches('.').to_owned())
        .filter(|id| !id.is_empty())
}

struct Running {
    child: Child,
    port: u16,
    generation: u64,
    session_id: Arc<StdMutex<Option<String>>>,
    stderr_tail: Arc<StdMutex<String>>,
}

struct Activity {
    in_flight: usize,
    last_used: Instant,
}

struct Inner {
    config: MariadbConfig,
    running: Mutex<Option<Running>>,
    activity: StdMutex<Activity>,
    generations: AtomicU64,
}

/// Keeps the tunnel open while a DB call uses it.
pub struct Lease {
    inner: Arc<Inner>,
    pub port: u16,
    pub generation: u64,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut activity = lock(&self.inner.activity);
        activity.in_flight = activity.in_flight.saturating_sub(1);
        activity.last_used = Instant::now();
    }
}

pub struct SsmTunnel {
    inner: Arc<Inner>,
}

impl SsmTunnel {
    pub fn new(config: MariadbConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                running: Mutex::new(None),
                activity: StdMutex::new(Activity {
                    in_flight: 0,
                    last_used: Instant::now(),
                }),
                generations: AtomicU64::new(0),
            }),
        }
    }

    /// Returns a lease on a live tunnel, opening one if none is running.
    pub async fn acquire(&self) -> Result<Lease, ToolError> {
        // Count the caller before opening so the reaper never closes a tunnel mid-open.
        let mut lease = {
            let mut activity = lock(&self.inner.activity);
            activity.in_flight += 1;
            activity.last_used = Instant::now();
            Lease {
                inner: self.inner.clone(),
                port: 0,
                generation: 0,
            }
        };

        let mut running = self.inner.running.lock().await;
        if let Some(current) = running.as_mut() {
            match current.child.try_wait() {
                Ok(None) => {
                    lease.port = current.port;
                    lease.generation = current.generation;
                    return Ok(lease);
                }
                Ok(Some(status)) => tracing::warn!(
                    "SSM tunnel on port {} exited ({}); reopening. {}",
                    current.port,
                    describe_exit(status),
                    lock(&current.stderr_tail).trim()
                ),
                Err(e) => tracing::warn!("SSM tunnel status unknown ({e}); reopening"),
            }
            if let Some(dead) = running.take() {
                close(dead, &self.inner.config, false).await;
            }
        }

        let opened = open(&self.inner).await?;
        lease.port = opened.port;
        lease.generation = opened.generation;
        tokio::spawn(reap_when_idle(self.inner.clone(), opened.generation));
        *running = Some(opened);
        Ok(lease)
    }

    /// Closes the tunnel the lease was taken from, unless it was already replaced.
    pub async fn reset(&self, generation: u64) {
        let mut running = self.inner.running.lock().await;
        if running.as_ref().is_some_and(|r| r.generation == generation)
            && let Some(current) = running.take()
        {
            tracing::info!("Closing SSM tunnel on port {} for reopen", current.port);
            close(current, &self.inner.config, false).await;
        }
    }

    pub async fn shutdown(&self) {
        if let Some(current) = self.inner.running.lock().await.take() {
            tracing::info!("Closing SSM tunnel on port {}", current.port);
            close(current, &self.inner.config, true).await;
        }
    }
}

async fn open(inner: &Inner) -> Result<Running, ToolError> {
    let config = &inner.config;
    let port = free_port()
        .map_err(|e| ToolError::state(format!("No free local port for the SSM tunnel: {e}")))?;
    let mut cmd = command(&config.aws_path);
    cmd.args(start_session_args(config, port))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| {
        ToolError::state(format!(
            "Failed to start '{}' (AWS CLI + session-manager-plugin are required): {e}",
            config.aws_path
        ))
    })?;

    let session_id = Arc::new(StdMutex::new(None));
    let stderr_tail = Arc::new(StdMutex::new(String::new()));
    let ready = Arc::new(StdMutex::new(false));
    if let Some(stdout) = child.stdout.take() {
        let (session_id, ready) = (session_id.clone(), ready.clone());
        drain_lines(stdout, move |line| {
            tracing::debug!("ssm: {line}");
            if let Some(id) = parse_session_id(line) {
                *lock(&session_id) = Some(id);
            }
            if line.contains(READY_LINE) {
                *lock(&ready) = true;
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let tail = stderr_tail.clone();
        drain_lines(stderr, move |line| {
            tracing::warn!("ssm stderr: {line}");
            let mut tail = lock(&tail);
            tail.push_str(line);
            tail.push('\n');
            let excess = tail.chars().count().saturating_sub(STDERR_TAIL_CHARS);
            if excess > 0 {
                *tail = tail.chars().skip(excess).collect();
            }
        });
    }

    let generation = inner.generations.fetch_add(1, Ordering::Relaxed) + 1;
    let mut running = Running {
        child,
        port,
        generation,
        session_id,
        stderr_tail,
    };
    let started = Instant::now();
    loop {
        if let Ok(Some(status)) = running.child.try_wait() {
            let tail = lock(&running.stderr_tail).trim().to_owned();
            return Err(ToolError::state(format!(
                "SSM port forwarding to {} exited ({}). Check AWS credentials, the instance id and session-manager-plugin. {tail}",
                config.target_instance,
                describe_exit(status)
            )));
        }
        let probe = started.elapsed() >= PROBE_AFTER && port_open(port).await;
        if *lock(&ready) || probe {
            tracing::info!(
                "SSM tunnel open: 127.0.0.1:{port} -> {} -> {}:{} ({} ms)",
                config.target_instance,
                config.remote_host,
                config.remote_port,
                started.elapsed().as_millis()
            );
            return Ok(running);
        }
        if started.elapsed() >= config.tunnel_open_timeout {
            let tail = lock(&running.stderr_tail).trim().to_owned();
            close(running, config, false).await;
            return Err(ToolError::state(format!(
                "SSM port forwarding did not open within {}s. {tail}",
                config.tunnel_open_timeout.as_secs()
            )));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Closes the tunnel once nobody used it for `tunnel_idle_timeout`.
async fn reap_when_idle(inner: Arc<Inner>, generation: u64) {
    loop {
        tokio::time::sleep(REAPER_INTERVAL).await;
        let mut running = inner.running.lock().await;
        if running.as_ref().is_none_or(|r| r.generation != generation) {
            return;
        }
        let idle = {
            let activity = lock(&inner.activity);
            activity.in_flight == 0
                && activity.last_used.elapsed() >= inner.config.tunnel_idle_timeout
        };
        if idle && let Some(current) = running.take() {
            tracing::info!("Closing idle SSM tunnel on port {}", current.port);
            close(current, &inner.config, false).await;
            return;
        }
    }
}

/// Kills the CLI with its session-manager-plugin child and ends the SSM session
/// (otherwise it lingers on AWS until its idle timeout).
async fn close(mut running: Running, config: &MariadbConfig, wait_terminate: bool) {
    #[cfg(windows)]
    if let Some(pid) = running.child.id() {
        // `Child::kill` only stops aws.exe; the plugin it spawned would keep the port.
        let argv = ["taskkill", "/PID", &pid.to_string(), "/T", "/F"].map(str::to_owned);
        run_with_timeout(&argv, KILL_TIMEOUT).await;
    }
    let _ = running.child.kill().await;

    let Some(id) = lock(&running.session_id).take() else {
        return;
    };
    let argv = [
        config.aws_path.as_str(),
        "ssm",
        "terminate-session",
        "--region",
        &config.region,
        "--session-id",
        &id,
    ]
    .map(str::to_owned);
    let terminate = async move {
        let result = run_with_timeout(&argv, TERMINATE_TIMEOUT).await;
        if !result.success() {
            tracing::debug!("terminate-session {id} failed: {}", result.stdout);
        }
    };
    if wait_terminate {
        terminate.await;
    } else {
        tokio::spawn(terminate);
    }
}

fn drain_lines<R>(reader: R, mut on_line: impl FnMut(&str) + Send + 'static)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).split(b'\n');
        while let Ok(Some(raw)) = lines.next_segment().await {
            let line = String::from_utf8_lossy(&raw);
            let line = line.trim();
            if !line.is_empty() {
                on_line(line);
            }
        }
    });
}

fn free_port() -> std::io::Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

async fn port_open(port: u16) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    matches!(
        tokio::time::timeout(Duration::from_secs(1), TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

fn describe_exit(status: ExitStatus) -> String {
    status
        .code()
        .map_or_else(|| "killed".to_owned(), |c| format!("exit code {c}"))
}

/// Poison-tolerant lock: the guarded data stays consistent even if a holder panicked.
fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_port_forwarding_args() {
        let config = MariadbConfig::default();
        let args = start_session_args(&config, 40123);
        assert_eq!(
            args,
            [
                "ssm",
                "start-session",
                "--region",
                "ap-northeast-2",
                "--target",
                &config.target_instance,
                "--document-name",
                "AWS-StartPortForwardingSessionToRemoteHost",
                "--parameters",
                &format!(
                    "host={},portNumber=3306,localPortNumber=40123",
                    config.remote_host
                ),
            ]
        );
    }

    #[test]
    fn parses_session_ids_from_cli_and_plugin_lines() {
        assert_eq!(
            parse_session_id("Starting session with SessionId: namsic-0a1b2c3d4e5f").as_deref(),
            Some("namsic-0a1b2c3d4e5f")
        );
        assert_eq!(
            parse_session_id("Port 40123 opened for sessionId namsic-0a1b2c3d4e5f.").as_deref(),
            Some("namsic-0a1b2c3d4e5f")
        );
        assert_eq!(parse_session_id("Waiting for connections..."), None);
    }

    #[tokio::test]
    async fn reports_missing_cli_without_leaking_the_lease() {
        let config = MariadbConfig {
            aws_path: "namsic-mcp-no-such-aws-cli".to_owned(),
            ..MariadbConfig::default()
        };
        let tunnel = SsmTunnel::new(config);
        let err = tunnel.acquire().await.err().unwrap();
        assert!(err.message().starts_with("Failed to start"), "{err}");
        assert_eq!(lock(&tunnel.inner.activity).in_flight, 0);
        assert!(tunnel.inner.running.lock().await.is_none());
    }

    #[test]
    fn free_port_is_nonzero() {
        assert_ne!(free_port().unwrap(), 0);
    }
}
