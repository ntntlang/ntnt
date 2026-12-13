//! Ordinary HTTP Intent cases run the live application in its own process.
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub(super) struct App {
    child: Child,
    pub(super) port: u16,
    report: Option<tempfile::TempDir>,
}

impl App {
    pub(super) fn start(exe: &Path, source: &Path, port: u16) -> anyhow::Result<Self> {
        let mut command = Command::new(exe);
        command.arg("run").env("NTNT_LISTEN_PORT", port.to_string());
        let report = if port == 0 {
            // App stdout can contain arbitrary text, including NTNT_READY lines.
            let mut builder = tempfile::Builder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(std::fs::Permissions::from_mode(0o700));
            }
            let dir = builder.prefix("ntnt-intent-").tempdir()?;
            command.arg("--intent-ready").arg(dir.path().join("port"));
            Some(dir)
        } else {
            None
        };
        let child = command
            .arg("--")
            .arg(source)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| anyhow::anyhow!("Failed to start app server: {e}"))?;
        let mut app = Self {
            child,
            port,
            report,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let interval = if port == 0 {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(500)
        };
        while Instant::now() < deadline {
            std::thread::sleep(interval);
            if let Some(status) = app.child.try_wait()? {
                anyhow::bail!("Server process exited with status {status} before becoming ready");
            }
            if let Some(dir) = &app.report {
                if let Some(bound) = reported_port(dir.path())? {
                    app.port = bound;
                    return Ok(app);
                }
            } else if TcpStream::connect_timeout(&addr, interval).is_ok() {
                return Ok(app);
            }
        }
        anyhow::bail!("Server failed to start within 30 seconds on port {port}")
    }

    pub(super) fn stop(mut self) -> io::Result<()> {
        self.child.kill()?;
        self.child.wait()?;
        if let Some(dir) = self.report.take() {
            dir.close()?;
        }
        Ok(())
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // Startup errors and unwinding must reap the child too.
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn reported_port(dir: &Path) -> io::Result<Option<u16>> {
    let mut bytes = [0; 2];
    match std::fs::File::open(dir.join("port")).and_then(|mut f| f.read_exact(&mut bytes)) {
        Ok(()) => match u16::from_be_bytes(bytes) {
            0 => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid bound port",
            )),
            port => Ok(Some(port)),
        },
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
