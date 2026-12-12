//! The API binary must shut down gracefully on a lone SIGINT and on a lone
//! SIGTERM.
//!
//! Orchestrators stop the API with SIGTERM and operators with Ctrl-C, and each
//! is sent alone. A shutdown that needs both hangs the CI step that runs the
//! binary briefly ("Declare RabbitMQ Judge topology with a brief API run")
//! until the job times out, and lets a lone SIGTERM kill the process without
//! draining it.
//!
//! Readiness is read from `/proc`, so the test is Linux-only, like the
//! deployments it guards.
#![cfg(target_os = "linux")]

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

const CSRF_SECRET: &str = "test-csrf-secret-012345678901234567890123";
/// Startup connects to PostgreSQL, migrates it and connects to Redis, each
/// under the API's own timeouts.
const STARTUP_DEADLINE: Duration = Duration::from_secs(120);
/// A graceful shutdown drains the server for at most 10 seconds and the
/// background runners for at most 30. Anything slower is the hang under test.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How much of the API log a failure message quotes.
const LOG_TAIL_LINES: usize = 40;

#[test]
#[ignore = "requires the PostgreSQL and Redis servers named by DATABASE_URL and PROJECT_BALLOON_TEST_REDIS_URL"]
fn api_shuts_down_on_a_single_sigint_or_sigterm() {
    for signal in ["INT", "TERM"] {
        let mut api = ApiProcess::start();
        api.wait_until_ready();
        api.signal(signal);
        let status = api.wait_for_exit(SHUTDOWN_DEADLINE).unwrap_or_else(|| {
            panic!(
                "SIG{signal}: the API was still running after {SHUTDOWN_DEADLINE:?}\n{}",
                api.log_tail()
            )
        });
        assert!(status.success(), "SIG{signal}: the API exited with {status}\n{}", api.log_tail());
        assert!(
            api.logged("API shutdown requested"),
            "SIG{signal}: the API exited without starting a graceful shutdown\n{}",
            api.log_tail()
        );
    }
}

/// One running API process with everything it logs streamed line by line.
struct ApiProcess {
    child: Child,
    log: Receiver<String>,
    lines: Vec<String>,
    address: Option<SocketAddr>,
}

impl ApiProcess {
    fn start() -> Self {
        // The inherited environment stays so coverage instrumentation keeps
        // reaching the child; the operator's own settings must not leak in.
        let mut command = Command::new(env!("CARGO_BIN_EXE_project-balloon-api"));
        command.env_remove("RUST_LOG");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("PROJECT_BALLOON_") {
                command.env_remove(name);
            }
        }
        command
            .env("DATABASE_URL", required("DATABASE_URL", "a PostgreSQL server"))
            .env("REDIS_URL", required("PROJECT_BALLOON_TEST_REDIS_URL", "a Redis server"))
            // An ephemeral port keeps parallel runs and local services apart.
            .env("PROJECT_BALLOON_API_BIND", "127.0.0.1:0")
            .env("PROJECT_BALLOON_RUN_MIGRATIONS", "true")
            .env("PROJECT_BALLOON_SECURE_COOKIES", "false")
            .env("PROJECT_BALLOON_CSRF_SECRET", CSRF_SECRET)
            .env("PROJECT_BALLOON_REALTIME_REDIS_ENABLED", "true")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("the API binary must start");
        let log = stream_lines(
            child.stdout.take().expect("stdout is piped"),
            child.stderr.take().expect("stderr is piped"),
        );
        Self { child, log, lines: Vec::new(), address: None }
    }

    /// Readiness is the state CI stops the API in: listening, able to stop
    /// gracefully, and reporting itself healthy.
    fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + STARTUP_DEADLINE;
        self.wait_for(deadline, "the API did not report a listening address", |api| {
            api.listening_address().is_some()
        });
        self.wait_for(deadline, "the API did not install its shutdown signal handlers", |api| {
            api.handles_shutdown_signals()
        });
        self.wait_for(deadline, "the API did not become healthy", |api| {
            api.http_status("/api/health") == Some(200)
        });
    }

    /// Polls `condition` until it holds. An API that exits during startup fails
    /// the test at once, with its log, instead of waiting out the deadline.
    fn wait_for(
        &mut self,
        deadline: Instant,
        failure: &str,
        mut condition: impl FnMut(&mut Self) -> bool,
    ) {
        while !condition(self) {
            if let Some(status) =
                self.child.try_wait().expect("the API exit status must be readable")
            {
                self.drain_log();
                panic!(
                    "{failure}: the API exited during startup with {status}\n{}",
                    self.log_tail()
                );
            }
            assert!(
                Instant::now() < deadline,
                "{failure} within {STARTUP_DEADLINE:?}\n{}",
                self.log_tail()
            );
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn listening_address(&mut self) -> Option<SocketAddr> {
        if self.address.is_none() {
            self.drain_log();
            self.address = self.lines.iter().find_map(|line| {
                let event: serde_json::Value = serde_json::from_str(line).ok()?;
                if event["fields"]["message"] != "API listening" {
                    return None;
                }
                event["fields"]["address"].as_str()?.parse().ok()
            });
        }
        self.address
    }

    /// Whether the process has handlers for SIGINT (2) and SIGTERM (15). A
    /// task installs them after the listening log line, and a signal that
    /// arrives earlier takes its default action and kills the API outright.
    fn handles_shutdown_signals(&self) -> bool {
        let Ok(status) = fs::read_to_string(format!("/proc/{}/status", self.child.id())) else {
            return false;
        };
        let Some(caught) = status.lines().find_map(|line| line.strip_prefix("SigCgt:")) else {
            return false;
        };
        // The mask is one bit per signal; the last 16 hex digits hold the
        // first 64 signals whatever the field's width.
        let caught = caught.trim();
        let low_bits = &caught[caught.len().saturating_sub(16)..];
        let Ok(mask) = u64::from_str_radix(low_bits, 16) else {
            return false;
        };
        [2, 15].into_iter().all(|signal| mask & (1 << (signal - 1)) != 0)
    }

    /// Status code of `GET {path}`. The status line is all the test needs, so
    /// it sends the request itself instead of pulling in an HTTP client.
    fn http_status(&mut self, path: &str) -> Option<u16> {
        let address = self.address?;
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5)).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).ok()?;
        let mut status_line = String::new();
        BufReader::new(stream).read_line(&mut status_line).ok()?;
        // `HTTP/1.1 200 OK`
        status_line.split(' ').nth(1)?.parse().ok()
    }

    fn signal(&self, name: &str) {
        let delivery = Command::new("kill")
            .args(["-s", name, &self.child.id().to_string()])
            .status()
            .expect("`kill` must be available to signal the API process");
        assert!(delivery.success(), "`kill` could not deliver SIG{name}");
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) =
                self.child.try_wait().expect("the API exit status must be readable")
            {
                self.read_remaining_log();
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn logged(&mut self, message: &str) -> bool {
        self.drain_log();
        self.lines.iter().any(|line| line.contains(message))
    }

    fn log_tail(&mut self) -> String {
        self.drain_log();
        let skip = self.lines.len().saturating_sub(LOG_TAIL_LINES);
        self.lines[skip..].join("\n")
    }

    fn drain_log(&mut self) {
        while let Ok(line) = self.log.try_recv() {
            self.lines.push(line);
        }
    }

    /// Reads what the API logged on its way out; both pipes reach EOF shortly
    /// after the process exits.
    fn read_remaining_log(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Ok(line) =
            self.log.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            self.lines.push(line);
        }
    }
}

impl Drop for ApiProcess {
    fn drop(&mut self) {
        // A failed assertion must not leave the API running.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn required(name: &str, describes: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| {
        panic!("{name} must name {describes}; see docs/dev/local-development.md")
    })
}

/// Forwards both of the API's output streams to one channel that ends once the
/// streams do.
fn stream_lines(stdout: ChildStdout, stderr: ChildStderr) -> Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    for stream in [Box::new(stdout) as Box<dyn Read + Send>, Box::new(stderr)] {
        let sender = sender.clone();
        thread::spawn(move || {
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
    }
    receiver
}
