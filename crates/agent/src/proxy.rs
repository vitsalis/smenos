use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::time::Duration as UreqDuration;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, LazyBuffers, NextTimeout, ShutdownHandle, Transport,
};

pub const BASE_URL: &str = "http://smenos-proxy.invalid";

pub fn agent(config: Config, socket: &Path) -> Result<ureq::Agent, String> {
    let metadata = std::fs::metadata(socket)
        .map_err(|error| format!("cannot access proxy_socket {}: {error}", socket.display()))?;
    if !metadata.file_type().is_socket() {
        return Err(format!(
            "proxy_socket {} is not a Unix socket",
            socket.display()
        ));
    }
    let probe = UnixStream::connect(socket).map_err(|error| {
        format!(
            "cannot connect to proxy_socket {}: {error}",
            socket.display()
        )
    })?;
    drop(probe);
    Ok(ureq::Agent::with_parts(
        config,
        UnixConnector {
            socket: socket.to_path_buf(),
        },
        UnixResolver,
    ))
}

#[derive(Debug)]
struct UnixResolver;

impl Resolver for UnixResolver {
    fn resolve(
        &self,
        _uri: &Uri,
        _config: &Config,
        _timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let mut addrs = self.empty();
        addrs.push(SocketAddr::from(([127, 0, 0, 1], 80)));
        Ok(addrs)
    }
}

#[derive(Debug)]
struct UnixConnector {
    socket: PathBuf,
}

impl Connector<()> for UnixConnector {
    type Out = UnixTransport;

    fn connect(
        &self,
        details: &ConnectionDetails,
        _chained: Option<()>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        if details.timeout.after.is_zero() {
            return Err(ureq::Error::Timeout(details.timeout.reason));
        }
        let stream = UnixStream::connect(&self.socket)?;
        let buffers = LazyBuffers::new(
            details.config.input_buffer_size(),
            details.config.output_buffer_size(),
        );
        let transport = UnixTransport::new(stream, buffers);
        (details.register_shutdown)(transport.shutdown_handle())?;
        Ok(Some(transport))
    }
}

struct UnixSocket(UnixStream);

impl ShutdownHandle for UnixSocket {
    fn shutdown(&self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

struct UnixTransport {
    stream: Arc<UnixSocket>,
    buffers: LazyBuffers,
    timeout_read: Option<UreqDuration>,
    timeout_write: Option<UreqDuration>,
}

impl UnixTransport {
    fn new(stream: UnixStream, buffers: LazyBuffers) -> Self {
        Self {
            stream: Arc::new(UnixSocket(stream)),
            buffers,
            timeout_read: None,
            timeout_write: None,
        }
    }

    fn shutdown_handle(&self) -> Weak<dyn ShutdownHandle> {
        Arc::downgrade(&self.stream) as Weak<dyn ShutdownHandle>
    }
}

impl fmt::Debug for UnixTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnixTransport").finish()
    }
}

fn ignore_macos_peer_closed_timeout(result: io::Result<()>) -> io::Result<()> {
    match result {
        #[cfg(target_os = "macos")]
        Err(ref error) if error.raw_os_error() == Some(22) => Ok(()),
        other => other,
    }
}

fn update_socket_timeout(
    timeout: NextTimeout,
    previous: &mut Option<UreqDuration>,
    stream: &UnixStream,
    setter: impl Fn(&UnixStream, Option<Duration>) -> io::Result<()>,
) -> io::Result<()> {
    let next = timeout.not_zero();
    if next != *previous {
        ignore_macos_peer_closed_timeout(setter(stream, next.map(|duration| *duration)))?;
        *previous = next;
    }
    Ok(())
}

fn is_timeout_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

impl Transport for UnixTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let timeout = timeout.for_write();
        if timeout.after.is_zero() {
            return Err(ureq::Error::Timeout(timeout.reason));
        }
        update_socket_timeout(
            timeout,
            &mut self.timeout_write,
            &self.stream.0,
            UnixStream::set_write_timeout,
        )?;
        let output = &self.buffers.output()[..amount];
        match (&self.stream.0).write_all(output) {
            Ok(()) => Ok(()),
            Err(error) if is_timeout_error(&error) => Err(ureq::Error::Timeout(timeout.reason)),
            Err(error) => Err(error.into()),
        }
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let timeout = timeout.for_read();
        if timeout.after.is_zero() {
            return Err(ureq::Error::Timeout(timeout.reason));
        }
        update_socket_timeout(
            timeout,
            &mut self.timeout_read,
            &self.stream.0,
            UnixStream::set_read_timeout,
        )?;
        let budget = timeout.not_zero().map(|duration| *duration);
        let started = Instant::now();
        let input = self.buffers.input_append_buf();
        let amount = loop {
            match (&self.stream.0).read(input) {
                Ok(amount) => break amount,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    let Some(limit) = budget else {
                        return Err(error.into());
                    };
                    let remaining = limit.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        return Err(ureq::Error::Timeout(timeout.reason));
                    }
                    ignore_macos_peer_closed_timeout(
                        self.stream.0.set_read_timeout(Some(remaining)),
                    )?;
                    self.timeout_read = Some(remaining.into());
                }
                Err(error) if is_timeout_error(&error) => {
                    return Err(ureq::Error::Timeout(timeout.reason));
                }
                Err(error) => return Err(error.into()),
            }
        };
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        let mut stream = &self.stream.0;
        if stream.set_nonblocking(true).is_err() {
            return false;
        }
        let mut buf = [0_u8; 1];
        let open = matches!(
            stream.read(&mut buf),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock
        );
        if stream.set_nonblocking(false).is_err() {
            return false;
        }
        open
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_closed_unix_stream_timeout_update_preserves_unread_bytes() {
        let (mut writer, reader) = match UnixStream::pair() {
            Ok(pair) => pair,
            Err(err) => panic!("unix stream pair: {err}"),
        };
        if let Err(err) = writer.write_all(b"buffered-reply") {
            panic!("write buffered bytes: {err}");
        }
        drop(writer);
        if let Err(err) =
            ignore_macos_peer_closed_timeout(reader.set_read_timeout(Some(Duration::from_secs(1))))
        {
            panic!("set_read_timeout after peer close failed: {err}");
        }
        let mut buf = Vec::new();
        if let Err(err) = reader.take(64).read_to_end(&mut buf) {
            panic!("read buffered bytes after peer close: {err}");
        }
        assert_eq!(buf, b"buffered-reply");
    }
}
