//! The sockets systemd hands a socket-activated service (`LISTEN_FDS`).
//!
//! Taken in `main`, before the runtime starts any thread: reading them also
//! clears `LISTEN_FDS` and `LISTEN_PID`, and the environment is only safe to
//! change while one thread runs. The crate marks each socket close-on-exec,
//! so a command a turn runs does not inherit it.

use darkwire_server::listen::Inherited;
use listenfd::ListenFd;

/// What the supervisor handed over. Empty when nothing was.
#[must_use]
pub fn take() -> Inherited {
    let mut fds = ListenFd::from_env();
    let mut inherited = Inherited::default();
    for index in 0..fds.len() {
        if let Ok(Some(listener)) = fds.take_unix_listener(index) {
            inherited.unix.push(listener);
        } else if let Ok(Some(listener)) = fds.take_tcp_listener(index) {
            inherited.tcp.push(listener);
        } else {
            inherited.other += 1;
        }
    }
    inherited
}
