//! Keep a real Unix listen queue full until the client has observed pressure.
use socket2::{Domain, SockAddr, Socket, Type};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;

pub fn fill(path: &Path) -> (UnixListener, Vec<Socket>) {
    let address = SockAddr::unix(path).unwrap();
    let listener = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
    listener.bind(&address).unwrap();
    listener.listen(1).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut pending = Vec::new();
    loop {
        assert!(pending.len() < 16, "listen(1) never saturated");
        let peer = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        peer.set_nonblocking(true).unwrap();
        match peer.connect(&address) {
            Ok(()) => pending.push(peer),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // Linux reports EAGAIN, Darwin ECONNREFUSED. Neither has a pending connect.
            Err(e) if matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::ECONNREFUSED)) => {
                assert!(!pending.is_empty(), "no peer connected before refusal");
                return (listener.into(), pending);
            }
            Err(e) => panic!("unexpected backlog error: {e}"),
        }
    }
}
