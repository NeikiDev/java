//! Loopback TCP plumbing for the debug relays (`dap_relay`, `test_runner`).

use std::{
    io,
    net::{Shutdown, TcpListener, TcpStream},
    thread,
    time::Duration,
};

/// How often the test runner looks for the end of a session.
pub const POLL_INTERVAL: Duration = Duration::from_millis(25);
/// The first and the longest pause between two looks at a waiting
/// listener. It starts short, so the editor that connects right after it got
/// the port is served at once, and doubles while nobody connects. The debug
/// relay keeps its listener open for restarts during the whole session, so
/// a fixed short pause would wake the CPU 40 times a second for as long as
/// the user debugs.
const ACCEPT_PAUSE_MIN: Duration = Duration::from_millis(5);
const ACCEPT_PAUSE_MAX: Duration = Duration::from_millis(250);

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
    let mut pause = ACCEPT_PAUSE_MIN;
    while keep_waiting() {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return Ok(Some(stream));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(pause);
                pause = (pause * 2).min(ACCEPT_PAUSE_MAX);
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

/// Two ends of a loopback connection, for tests that stand in for the
/// editor or the server. Reads time out instead of hanging a failed test.
#[cfg(any(test, feature = "test-util"))]
pub fn connected_streams() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    for stream in [&client, &server] {
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
    }
    (client, server)
}
