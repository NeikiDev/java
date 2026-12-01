//! Loopback TCP plumbing for the debug relays (`dap_relay`, `test_runner`).

use std::{
    io,
    net::{Shutdown, TcpListener, TcpStream},
    thread,
    time::Duration,
};

/// How often a non-blocking listener is polled.
pub const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// A non-blocking listener on a free loopback port (never reachable from
/// other machines).
pub fn bind_loopback() -> io::Result<TcpListener> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Accept one connection from a non-blocking listener while `keep_waiting`
/// holds; the stream is returned in blocking mode.
pub fn accept_while(
    listener: &TcpListener,
    keep_waiting: impl Fn() -> bool,
) -> io::Result<Option<TcpStream>> {
    while keep_waiting() {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return Ok(Some(stream));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(POLL_INTERVAL);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Run both directions of a relay between `editor` and `adapter` until one
/// side closes: `to_adapter` on a scoped thread, `to_editor` on this one.
/// Both streams are shut down at the end, so the other direction stops too.
pub fn relay(
    editor: &TcpStream,
    adapter: &TcpStream,
    to_adapter: impl FnOnce() -> io::Result<()> + Send,
    to_editor: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    editor.set_nodelay(true)?;
    adapter.set_nodelay(true)?;
    thread::scope(|scope| {
        let requests = scope.spawn(|| {
            let result = to_adapter();
            let _ = adapter.shutdown(Shutdown::Both);
            result
        });
        let responses = to_editor();
        let _ = editor.shutdown(Shutdown::Both);
        let _ = adapter.shutdown(Shutdown::Both);
        responses.and(requests.join().unwrap())
    })
}
