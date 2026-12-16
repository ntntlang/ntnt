//! Bounded server-side sockets. No outbound connect authority is exposed.
use crate::interpreter::Value;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

type R<T> = Result<T, String>;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static BUFFERS: AtomicUsize = AtomicUsize::new(0);
static OWNERS: OnceLock<Mutex<Vec<Weak<Owner>>>> = OnceLock::new();
const HANDLE_LIMIT: usize = 128;
const BUFFER_LIMIT: usize = 16 * 1024 * 1024;
struct Permit {
    counter: &'static AtomicUsize,
    amount: usize,
}
impl Permit {
    fn reserve(counter: &'static AtomicUsize, amount: usize, limit: usize) -> R<Self> {
        counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                n.checked_add(amount).filter(|n| *n <= limit)
            })
            .map_err(|_| "capacity: TCP resource limit".to_string())?;
        Ok(Self { counter, amount })
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.amount, Ordering::AcqRel);
    }
}
enum Socket {
    Listener(TcpListener),
    Stream(TcpStream),
}
struct Open {
    socket: Socket,
    write_shutdown: bool,
    framing: Option<Framing>,
    _permit: Permit,
}
pub struct Owner {
    state: Mutex<Option<Open>>,
}
impl std::fmt::Debug for Owner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<opaque TCP socket>")
    }
}
impl Owner {
    fn lock(&self) -> R<MutexGuard<'_, Option<Open>>> {
        self.state.try_lock().map_err(|e| match e {
            std::sync::TryLockError::WouldBlock => "busy: socket operation in progress".into(),
            std::sync::TryLockError::Poisoned(_) => "system: poisoned socket owner".into(),
        })
    }
    fn new(socket: Socket, permit: Permit) -> R<Arc<Self>> {
        let owner = Arc::new(Self {
            state: Mutex::new(Some(Open {
                socket,
                write_shutdown: false,
                framing: None,
                _permit: permit,
            })),
        });
        let mut owners = OWNERS
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .map_err(|_| "system: poisoned socket registry".to_string())?;
        owners.retain(|w| w.strong_count() != 0);
        owners.push(Arc::downgrade(&owner));
        Ok(owner)
    }
}
fn unregister(owner: &Owner) -> R<()> {
    if let Some(owners) = OWNERS.get() {
        owners
            .lock()
            .map_err(|_| "system: poisoned TCP registry during cleanup".to_string())?
            .retain(|w| !std::ptr::eq(w.as_ptr(), owner));
    }
    Ok(())
}
impl Drop for Owner {
    fn drop(&mut self) {
        if let Err(error) = unregister(self) {
            // Drop cannot return an error. Report best-effort without panicking;
            // descriptor/permit fields still drop even when bookkeeping is poisoned.
            let _ = writeln!(io::stderr(), "TCP cleanup failed: {error}");
        }
    }
}
pub fn shutdown() -> R<()> {
    let snapshot = OWNERS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .map_err(|_| "system: poisoned TCP shutdown registry".to_string())?
        .iter()
        .filter_map(Weak::upgrade)
        .collect::<Vec<_>>();
    let end = now() + Duration::from_secs(60);
    for owner in snapshot {
        loop {
            match owner.lock() {
                Ok(mut state) => {
                    let open = state.take();
                    drop(state);
                    drop(open);
                    unregister(&owner)?;
                    break;
                }
                Err(e) if e.starts_with("busy:") => retry(end)?,
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

fn integer(value: Option<&Value>, default: i64, low: i64, high: i64) -> R<i64> {
    match value {
        None => Ok(default),
        Some(Value::Int(n)) if (low..=high).contains(n) => Ok(*n),
        _ => Err(format!(
            "invalid_argument: integer must be in {low}..{high}"
        )),
    }
}
// Every TCP deadline reads this clock. Reader tests control it on the
// calling thread while bytes still cross real sockets.
#[cfg(not(test))]
fn now() -> Instant {
    Instant::now()
}
#[cfg(test)]
use tests::now;
fn deadline(value: Option<&Value>) -> R<Instant> {
    Ok(now() + Duration::from_millis(integer(value, 5000, 1, 60000)? as u64))
}
fn retry(end: Instant) -> R<()> {
    let remaining = end
        .checked_duration_since(now())
        .ok_or("timeout: TCP operation deadline")?;
    std::thread::sleep(remaining.min(Duration::from_millis(1)));
    Ok(())
}
fn io_error(e: io::Error) -> String {
    format!("io: {e}")
}
fn owner(value: &Value) -> R<&Arc<Owner>> {
    match value {
        Value::TcpListener(o) | Value::TcpStream(o) => Ok(o),
        Value::TcpReader(r) => Ok(&r.owner),
        _ => Err("invalid_argument: expected native TCP socket".into()),
    }
}
fn stream_owner(value: &Value) -> R<&Arc<Owner>> {
    match value {
        Value::TcpStream(o) => Ok(o),
        _ => Err("invalid_argument: expected native TcpStream".into()),
    }
}
fn address(addr: SocketAddr) -> Value {
    Value::Map(HashMap::from([
        ("host".into(), Value::String(addr.ip().to_string())),
        ("port".into(), Value::Int(i64::from(addr.port()))),
    ]))
}
pub fn listen(args: &[Value]) -> R<Value> {
    let port = integer(args.first(), 0, 0, 65535)? as u16;
    let mut host: IpAddr = std::net::Ipv4Addr::LOCALHOST.into();
    if let Some(options) = args.get(1) {
        let Value::Map(options) = options else {
            return Err("invalid_argument: options must be Map".into());
        };
        for (key, value) in options {
            if key != "host" {
                return Err("invalid_argument: unknown tcp_listen option".into());
            }
            let Value::String(s) = value else {
                return Err("invalid_argument: host must be literal IP".into());
            };
            host = s
                .parse()
                .map_err(|_| "invalid_argument: host must be literal IP".to_string())?;
        }
    }
    let permit = Permit::reserve(&LIVE, 1, HANDLE_LIMIT)?;
    let listener = TcpListener::bind(SocketAddr::new(host, port)).map_err(io_error)?;
    listener.set_nonblocking(true).map_err(io_error)?;
    Ok(Value::TcpListener(Owner::new(
        Socket::Listener(listener),
        permit,
    )?))
}
pub fn accept(args: &[Value]) -> R<Value> {
    let end = deadline(args.get(1))?;
    let Value::TcpListener(owner) = &args[0] else {
        return Err("invalid_argument: expected native TcpListener".into());
    };
    let state = owner.lock()?;
    let Some(Open {
        socket: Socket::Listener(listener),
        ..
    }) = state.as_ref()
    else {
        return Err("closed: listener".into());
    };
    let permit = Permit::reserve(&LIVE, 1, HANDLE_LIMIT)?;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(true).map_err(io_error)?;
                return Ok(Value::TcpStream(Owner::new(
                    Socket::Stream(stream),
                    permit,
                )?));
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                retry(end)?
            }
            Err(e) => return Err(io_error(e)),
        }
    }
}
pub fn read(args: &[Value]) -> R<Value> {
    let count = integer(args.get(1), 0, 1, 65536)? as usize;
    let end = deadline(args.get(2))?;
    let owner = stream_owner(&args[0])?;
    let mut state = owner.lock()?;
    if state.as_ref().is_some_and(|open| open.framing.is_some()) {
        return Err("read_owned: stream has an attached TcpReader".into());
    }
    let Some(Open {
        socket: Socket::Stream(stream),
        ..
    }) = state.as_mut()
    else {
        return Err("closed: stream".into());
    };
    let _buffer = Permit::reserve(&BUFFERS, count, BUFFER_LIMIT)?;
    let mut bytes = vec![0; count];
    loop {
        match stream.read(&mut bytes) {
            Ok(0) => return Ok(Value::none()),
            Ok(n) => {
                bytes.truncate(n);
                bytes.shrink_to_fit();
                return Ok(Value::some(Value::byte_array(bytes)));
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                #[cfg(test)]
                if let Some(on_pending) = tests::ON_PENDING_READ.take() {
                    on_pending();
                }
                retry(end)?
            }
            Err(e) => return Err(io_error(e)),
        }
    }
}
pub fn write(args: &[Value]) -> R<Value> {
    let end = deadline(args.get(2))?;
    let count = match &args[1] {
        Value::String(s) => s.len(),
        Value::Array(a) => {
            if a.len() > 65536 || !a.is_byte_list() {
                return Err("invalid_argument: expected bytes in 0..255, at most 65536".into());
            }
            a.len()
        }
        _ => return Err("invalid_argument: expected String or Array<Int>".into()),
    };
    if count > 65536 {
        return Err("invalid_argument: write exceeds 65536 bytes".into());
    }
    let owner = stream_owner(&args[0])?;
    let mut state = owner.lock()?;
    if state.as_ref().is_some_and(|open| open.write_shutdown) {
        return Err("closed: stream write side is shut down".into());
    }
    let Some(Open {
        socket: Socket::Stream(stream),
        ..
    }) = state.as_mut()
    else {
        return Err("closed: stream".into());
    };
    let _buffer = Permit::reserve(&BUFFERS, count, BUFFER_LIMIT)?;
    let bytes = match &args[1] {
        Value::String(s) => s.as_bytes().into(),
        Value::Array(a) => a.checked_bytes().expect("validated integer bytes"),
        _ => unreachable!(),
    };
    let mut written = 0;
    while written < bytes.len() {
        let error = match stream.write(&bytes[written..]) {
            Ok(0) => Some("io: zero-length write".into()),
            Ok(n) => {
                written += n;
                if written < bytes.len() && now() >= end {
                    Some("timeout: write deadline".into())
                } else {
                    None
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                retry(end).err()
            }
            Err(e) => Some(io_error(e)),
        };
        if let Some(error) = error {
            let open = state.take();
            drop(state);
            drop(open);
            let mut message =
                format!("write_failed: stream_closed=true; bytes_written={written}; {error}");
            if let Err(cleanup) = unregister(owner) {
                message.push_str(&format!("; {cleanup}"));
            }
            return Err(message);
        }
    }
    Ok(Value::Int(written as i64))
}
pub fn local_addr(args: &[Value]) -> R<Value> {
    let state = owner(&args[0])?.lock()?;
    let open = state.as_ref().ok_or("closed: socket")?;
    Ok(address(
        match &open.socket {
            Socket::Listener(l) => l.local_addr(),
            Socket::Stream(s) => s.local_addr(),
        }
        .map_err(io_error)?,
    ))
}
pub fn peer_addr(args: &[Value]) -> R<Value> {
    let state = stream_owner(&args[0])?.lock()?;
    let Some(Open {
        socket: Socket::Stream(s),
        ..
    }) = state.as_ref()
    else {
        return Err("closed: stream".into());
    };
    Ok(address(s.peer_addr().map_err(io_error)?))
}
pub fn shutdown_stream(args: &[Value]) -> R<Value> {
    let how = match &args[1] {
        Value::String(s) => match s.as_str() {
            "read" => Shutdown::Read,
            "write" => Shutdown::Write,
            "both" => Shutdown::Both,
            _ => return Err("invalid_argument: shutdown expects read/write/both".into()),
        },
        _ => return Err("invalid_argument: shutdown expects String".into()),
    };
    let mut state = stream_owner(&args[0])?.lock()?;
    let Some(Open {
        socket: Socket::Stream(s),
        ..
    }) = state.as_ref()
    else {
        return Err("closed: stream".into());
    };
    s.shutdown(how).map_err(io_error)?;
    if matches!(how, Shutdown::Read | Shutdown::Both) {
        if let Some(frame) = state.as_mut().and_then(|open| open.framing.as_mut()) {
            frame.eof = true;
        }
    }
    if matches!(how, Shutdown::Write | Shutdown::Both) {
        if let Some(open) = state.as_mut() {
            open.write_shutdown = true;
        }
    }
    Ok(Value::Unit)
}
pub fn close(args: &[Value]) -> R<Value> {
    let mut state = owner(&args[0])?.lock()?;
    let open = state.take();
    drop(state);
    drop(open);
    unregister(owner(&args[0])?)?;
    Ok(Value::Unit)
}

struct Framing {
    // Fixed initialized storage avoids Vec growth and a separate read scratch allocation.
    bytes: Box<[u8]>,
    len: usize,
    eof: bool,
    _permit: Permit,
}
/// Reader aliases share this lease; its last Drop closes the actual shared socket.
/// Owner has no back-reference to the lease, so it cannot form an Arc cycle.
pub struct ReaderLease {
    owner: Arc<Owner>,
}
impl std::fmt::Debug for ReaderLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<opaque TCP reader>")
    }
}
impl Drop for ReaderLease {
    fn drop(&mut self) {
        match self.owner.state.lock() {
            Ok(mut state) => {
                let open = state.take();
                drop(state);
                drop(open);
            }
            Err(e) => {
                // Poison must not retain socket/buffer authority after the last reader disappears.
                let open = e.into_inner().take();
                drop(open);
                let _ = writeln!(io::stderr(), "TCP reader cleanup: poisoned socket owner");
            }
        }
        if let Err(e) = unregister(&self.owner) {
            let _ = writeln!(io::stderr(), "TCP reader cleanup: {e}");
        }
    }
}
pub fn reader(args: &[Value]) -> R<Value> {
    let mut cap = 65536;
    if let Some(options) = args.get(1) {
        let Value::Map(options) = options else {
            return Err("invalid_argument: reader options must be Map".into());
        };
        for (key, value) in options {
            if key != "max_buffer_bytes" {
                return Err("invalid_argument: unknown reader option".into());
            }
            cap = integer(Some(value), 65536, 1, 65536)? as usize;
        }
    }
    let owner = stream_owner(&args[0])?;
    let mut state = owner.lock()?;
    let open = state.as_mut().ok_or("closed: stream")?;
    if open.framing.is_some() {
        return Err("read_owned: stream already has a TcpReader".into());
    }
    let permit = Permit::reserve(&BUFFERS, cap, BUFFER_LIMIT)?;
    let bytes = vec![0; cap].into_boxed_slice();
    open.framing = Some(Framing {
        bytes,
        len: 0,
        eof: false,
        _permit: permit,
    });
    Ok(Value::TcpReader(Arc::new(ReaderLease {
        owner: owner.clone(),
    })))
}
fn reader_owner(value: &Value) -> R<&Arc<Owner>> {
    match value {
        Value::TcpReader(r) => Ok(&r.owner),
        _ => Err("invalid_argument: expected native TcpReader".into()),
    }
}
fn frame_output(frame: &mut Framing, count: usize) -> R<Value> {
    let _output = Permit::reserve(&BUFFERS, count, BUFFER_LIMIT)?;
    // Reserve before allocation and consumption: a capacity error never loses a frame.
    let result = Value::byte_array(frame.bytes[..count].to_vec());
    frame.bytes.copy_within(count..frame.len, 0);
    frame.len -= count;
    Ok(result)
}
pub fn read_exact(args: &[Value]) -> R<Value> {
    let count = integer(args.get(1), 0, 1, 65536)? as usize;
    let end = deadline(args.get(2))?;
    read_frame(&args[0], count, None, end)
}
pub fn read_until(args: &[Value]) -> R<Value> {
    let max = integer(args.get(2), 0, 1, 65536)? as usize;
    let end = deadline(args.get(3))?;
    let length = match &args[1] {
        Value::String(s) => s.len(),
        Value::Array(a) => a.len(),
        _ => return Err("invalid_argument: delimiter must be String or Array<Int>".into()),
    };
    if length == 0 || length > max {
        return Err("invalid_argument: delimiter length must be in 1..max_bytes".into());
    }
    if let Value::Array(a) = &args[1] {
        if !a.is_byte_list() {
            return Err("invalid_argument: delimiter requires integer bytes in 0..255".into());
        }
    }
    let amount = length
        .checked_mul(1 + std::mem::size_of::<usize>())
        .ok_or("capacity: matcher overflow")?;
    let _matcher = Permit::reserve(&BUFFERS, amount, BUFFER_LIMIT)?;
    let delimiter = match &args[1] {
        Value::String(s) => s.as_bytes().into(),
        Value::Array(a) => a.checked_bytes().expect("validated integer bytes"),
        _ => unreachable!(),
    };
    let mut prefix = vec![0; length];
    let mut matched = 0;
    for i in 1..length {
        while matched > 0 && delimiter[i] != delimiter[matched] {
            matched = prefix[matched - 1];
        }
        if delimiter[i] == delimiter[matched] {
            matched += 1;
        }
        prefix[i] = matched;
    }
    read_frame(&args[0], max, Some((&delimiter, &prefix)), end)
}
fn read_frame(
    value: &Value,
    max: usize,
    delimiter: Option<(&[u8], &[usize])>,
    end: Instant,
) -> R<Value> {
    let mut state = reader_owner(value)?.lock()?;
    let open = state.as_mut().ok_or("closed: stream")?;
    let Socket::Stream(stream) = &mut open.socket else {
        return Err("invalid_argument: expected stream".into());
    };
    let frame = open.framing.as_mut().ok_or("closed: reader")?;
    if max > frame.bytes.len() {
        return Err("invalid_argument: requested frame exceeds reader buffer cap".into());
    }
    let mut scanned = 0;
    let mut matched = 0;
    let mut did_io = false;
    loop {
        let error = |message: &str, len: usize| format!("{message}; buffered_bytes={len}");
        if did_io && now() >= end {
            return Err(error("timeout: frame deadline", frame.len));
        }
        let complete = if let Some((delimiter, prefix)) = delimiter {
            let mut complete = None;
            while scanned < frame.len.min(max) {
                if did_io && scanned % 1024 == 0 && now() >= end {
                    return Err(error("timeout: frame deadline", frame.len));
                }
                let byte = frame.bytes[scanned];
                while matched > 0 && byte != delimiter[matched] {
                    matched = prefix[matched - 1];
                }
                if byte == delimiter[matched] {
                    matched += 1;
                }
                scanned += 1;
                if matched == delimiter.len() {
                    complete = Some(scanned);
                    break;
                }
            }
            complete
        } else {
            (frame.len >= max).then_some(max)
        };
        if let Some(count) = complete {
            return frame_output(frame, count).map_err(|e| error(&e, frame.len));
        }
        if frame.len >= max {
            return Err(error(
                "oversize: delimiter not found within max_bytes",
                frame.len,
            ));
        }
        if frame.eof {
            return Err(error("eof: incomplete frame", frame.len));
        }
        if now() >= end {
            return Err(error("timeout: frame deadline", frame.len));
        }
        did_io = true;
        match stream.read(&mut frame.bytes[frame.len..]) {
            Ok(0) => frame.eof = true,
            Ok(n) => frame.len += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                #[cfg(test)]
                tests::reader_waits(frame.len);
                retry(end).map_err(|e| error(&e, frame.len))?;
            }
            Err(e) => return Err(error(&io_error(e), frame.len)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn pair() -> (Value, TcpStream) {
        let listener = listen(&[Value::Int(0)]).unwrap();
        let Value::Map(addr) = local_addr(std::slice::from_ref(&listener)).unwrap() else {
            panic!()
        };
        let Value::Int(port) = addr["port"] else {
            panic!()
        };
        let client = TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
        let stream = accept(std::slice::from_ref(&listener)).unwrap();
        close(&[listener]).unwrap();
        (stream, client)
    }
    #[test]
    fn reader_capacity_failure_preserves_attachment_and_completed_frame() {
        let _serial = TEST_LOCK.lock().unwrap();
        let (stream, mut client) = pair();
        let all = Permit::reserve(&BUFFERS, BUFFER_LIMIT, BUFFER_LIMIT).unwrap();
        assert!(reader(std::slice::from_ref(&stream))
            .unwrap_err()
            .starts_with("capacity:"));
        drop(all);
        client.write_all(b"ab!").unwrap();
        // A failed constructor leaves raw read authority intact.
        assert!(
            matches!(read(&[stream.clone(), Value::Int(1)]).unwrap(), Value::EnumValue { variant, .. } if variant == "Some")
        );
        let reader = reader(&[
            stream.clone(),
            Value::Map(HashMap::from([("max_buffer_bytes".into(), Value::Int(32))])),
        ])
        .unwrap();
        let all = Permit::reserve(&BUFFERS, BUFFER_LIMIT - 32, BUFFER_LIMIT).unwrap();
        let e = read_exact(&[reader.clone(), Value::Int(2)]).unwrap_err();
        assert!(
            e.starts_with("capacity:") && e.contains("buffered_bytes=2"),
            "{e}"
        );
        drop(all);
        assert_eq!(
            read_exact(&[reader.clone(), Value::Int(2)])
                .unwrap()
                .to_string(),
            "[98, 33]"
        );
        assert_eq!(BUFFERS.load(Ordering::Acquire), 32);
        close(&[stream]).unwrap();
        assert_eq!(BUFFERS.load(Ordering::Acquire), 0);
        assert!(read_exact(&[reader, Value::Int(1)])
            .unwrap_err()
            .starts_with("closed:"));
        assert_eq!(LIVE.load(Ordering::Acquire), 0);
    }
    #[test]
    fn reader_global_shutdown_and_write_failure_dispose_framing() {
        let _serial = TEST_LOCK.lock().unwrap();
        let (stream, client) = pair();
        let reader = reader(std::slice::from_ref(&stream)).unwrap();
        // Force the OS write side closed without the public preflight flag, reproducing fatal write cleanup.
        let state = stream_owner(&stream).unwrap().lock().unwrap();
        let Socket::Stream(s) = &state.as_ref().unwrap().socket else {
            panic!()
        };
        s.shutdown(Shutdown::Write).unwrap();
        drop(state);
        assert!(write(&[stream.clone(), Value::String("x".into())])
            .unwrap_err()
            .starts_with("write_failed:"));
        assert_eq!(BUFFERS.load(Ordering::Acquire), 0);
        assert!(read_exact(&[reader, Value::Int(1)])
            .unwrap_err()
            .starts_with("closed:"));
        drop(client);
        let (stream, _client) = pair();
        let reader = super::reader(std::slice::from_ref(&stream)).unwrap();
        shutdown().unwrap();
        assert_eq!(BUFFERS.load(Ordering::Acquire), 0);
        assert!(read_exact(&[reader, Value::Int(1)])
            .unwrap_err()
            .starts_with("closed:"));
        close(&[stream]).unwrap();
    }
    #[test]
    fn native_observer_denies_reader_callbacks_without_consuming_socket_bytes() {
        let _serial = TEST_LOCK.lock().unwrap();
        let (stream, mut client) = pair();
        let reader = reader(std::slice::from_ref(&stream)).unwrap();
        client.write_all(b"x").unwrap();
        for name in ["tcp_reader", "tcp_read_exact", "tcp_read_until"] {
            for expression in [
                "alias(reader, 1)",
                "sort_by([reader, 1], alias)",
                "reduce([alias], [reader, 1], sort_by)",
            ] {
                let mut interp = crate::interpreter::Interpreter::new();
                interp.configure_native_test("entry");
                interp.set_execution_mode(crate::interpreter::ExecutionMode::Normal);
                interp.define_global("reader".into(), reader.clone());
                let source = format!("import {{ {name} }} from \"std/net\"\nimport {{ sort_by }} from \"std/collections\"\nlet alias = {name}\n{expression}");
                let program =
                    crate::parser::Parser::new(crate::lexer::Lexer::new(&source).collect())
                        .parse()
                        .unwrap();
                assert!(interp
                    .eval(&program)
                    .unwrap_err()
                    .to_string()
                    .contains("Unsupported native test capability"));
            }
        }
        assert_eq!(
            read_exact(&[reader.clone(), Value::Int(1)])
                .unwrap()
                .to_string(),
            "[120]"
        );
        close(&[reader]).unwrap();
    }
    #[test]
    fn poisoned_registry_returns_system_error_without_panicking_on_cleanup() {
        let _serial = TEST_LOCK.lock().unwrap();
        let listener = listen(&[Value::Int(0)]).unwrap();
        let registry = OWNERS.get().unwrap();
        let _ = std::panic::catch_unwind(|| {
            let _guard = registry.lock().unwrap();
            panic!("injected registry poison");
        });
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            close(std::slice::from_ref(&listener))
        }));
        // Restore only this test's deliberately poisoned registry before assertions/drop.
        registry.clear_poison();
        assert!(
            result.is_ok(),
            "socket cleanup must not panic on registry poison"
        );
        assert!(result.unwrap().unwrap_err().starts_with("system:"));
        close(&[listener]).unwrap();
        assert_eq!(LIVE.load(Ordering::Acquire), 0);
    }
    const HANG_GUARD: Duration = Duration::from_secs(60);
    thread_local! {
        pub(super) static ON_PENDING_READ: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
    }

    #[test]
    fn independent_socket_progress_during_pending_read() {
        let _serial = TEST_LOCK.lock().unwrap();
        let (stream, _silent_peer) = pair();
        let arc = stream_owner(&stream).unwrap().clone();
        std::thread::scope(|scope| {
            let (pending, observed) = std::sync::mpsc::channel();
            let (resume, released) = std::sync::mpsc::channel();
            let worker = scope.spawn(move || {
                // Hold the first empty read across both checks, even if its deadline passes.
                ON_PENDING_READ.set(Some(Box::new(move || {
                    pending.send(()).unwrap();
                    released.recv_timeout(HANG_GUARD).unwrap();
                })));
                read(&[Value::TcpStream(arc), Value::Int(1), Value::Int(100)]).unwrap_err()
            });
            observed.recv_timeout(HANG_GUARD).unwrap();
            let other = listen(&[Value::Int(0)]).unwrap();
            close(&[other]).unwrap();
            assert!(close(std::slice::from_ref(&stream))
                .unwrap_err()
                .starts_with("busy:"));
            resume.send(()).unwrap();
            assert!(worker.join().unwrap().starts_with("timeout:"));
        });
        close(&[stream]).unwrap();
    }

    // Reader tests move only this module's clock, on the reading thread.
    // Every byte still crosses real loopback TCP. The real-time guard fails a
    // stalled fixture instead of letting it spin on one virtual instant.
    type OnReaderWait = Box<dyn FnMut(usize)>;
    thread_local! {
        static CLOCK: std::cell::Cell<Option<(Instant, Instant)>> =
            const { std::cell::Cell::new(None) };
        static ON_READER_WAIT: std::cell::Cell<Option<OnReaderWait>> =
            const { std::cell::Cell::new(None) };
    }
    pub(super) fn now() -> Instant {
        match CLOCK.get() {
            Some((at, guard)) => {
                assert!(Instant::now() < guard, "stalled TCP reader fixture");
                at
            }
            None => Instant::now(),
        }
    }
    pub(super) fn reader_waits(buffered: usize) {
        if let Some(mut on_wait) = ON_READER_WAIT.take() {
            on_wait(buffered);
            ON_READER_WAIT.set(Some(on_wait));
        }
    }
    fn frozen<T>(run: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        CLOCK.set(Some((start, start + HANG_GUARD)));
        let result = run();
        CLOCK.set(None);
        result
    }
    /// Make one reader call from the current virtual instant. Each time the
    /// reader waits after buffering every byte queued so far (`expected`),
    /// move the clock to the next fragment's offset from that instant, then
    /// queue the fragment.
    fn gated(
        peer: &TcpStream,
        mut expected: usize,
        fragments: &[(Duration, &'static [u8])],
        call: impl FnOnce() -> R<Value>,
    ) -> R<Value> {
        let start = now();
        let mut peer = peer.try_clone().unwrap();
        let mut pending: std::collections::VecDeque<_> = fragments.iter().copied().collect();
        let released = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = released.clone();
        ON_READER_WAIT.set(Some(Box::new(move |held| {
            assert!(
                held <= expected,
                "reader holds bytes that were never queued"
            );
            if held < expected {
                return; // A queued fragment has not arrived yet.
            }
            let (at, bytes) = pending
                .pop_front()
                .expect("reader waited after consuming every fragment");
            let (current, guard) = CLOCK.get().unwrap();
            assert!(start + at >= current, "reader clock only moves forward");
            CLOCK.set(Some((start + at, guard)));
            peer.write_all(bytes).unwrap();
            expected += bytes.len();
            count.set(count.get() + 1);
        })));
        let result = call();
        ON_READER_WAIT.take();
        assert_eq!(released.get(), fragments.len(), "every fragment was queued");
        result
    }
    fn held(reader: &Value) -> usize {
        let state = reader_owner(reader).unwrap().lock().unwrap();
        state.as_ref().unwrap().framing.as_ref().unwrap().len
    }
    fn frame(bytes: &[u8]) -> String {
        Value::byte_array(bytes.to_vec()).to_string()
    }
    const BUDGET_MS: i64 = 100;
    const BUDGET: Duration = Duration::from_millis(BUDGET_MS as u64);

    #[test]
    fn reader_split_delimiter_keeps_one_call_budget() {
        let _serial = TEST_LOCK.lock().unwrap();
        let until = |reader: &Value| {
            read_until(&[
                reader.clone(),
                Value::String("\r\n".into()),
                Value::Int(32),
                Value::Int(BUDGET_MS),
            ])
        };
        // The first fragment ends inside the delimiter and arrives halfway
        // through the budget. That progress must not renew the budget: the
        // same suffix completes the frame just before the call's original
        // deadline and is left unread at it.
        for (last, expires) in [(BUDGET, true), (BUDGET - Duration::from_nanos(1), false)] {
            frozen(|| {
                let (stream, peer) = pair();
                let reader = reader(&[stream]).unwrap();
                let first = gated(
                    &peer,
                    0,
                    &[(BUDGET / 2, b"binary\0\xff\r"), (last, b"\nnext")],
                    || until(&reader),
                );
                if expires {
                    let e = first.unwrap_err();
                    assert!(
                        e.starts_with("timeout:") && e.contains("buffered_bytes=9"),
                        "{e}"
                    );
                    // A new call has its own budget. It buffers the queued
                    // suffix however TCP splits it, then expires at its own
                    // deadline.
                    let e = gated(&peer, 14, &[(BUDGET, b"")], || {
                        read_exact(&[reader.clone(), Value::Int(15), Value::Int(BUDGET_MS)])
                    })
                    .unwrap_err();
                    assert!(
                        e.starts_with("timeout:") && e.contains("buffered_bytes=14"),
                        "{e}"
                    );
                    // The frame now comes from the buffer and leaves its
                    // overread for the next one.
                    let buffered = gated(&peer, 14, &[], || until(&reader)).unwrap();
                    assert_eq!(buffered.to_string(), frame(b"binary\0\xff\r\n"));
                    assert_eq!(held(&reader), 4);
                } else {
                    assert_eq!(first.unwrap().to_string(), frame(b"binary\0\xff\r\n"));
                }
                // Whatever part of `next` arrived with the delimiter, the next
                // frame holds it exactly once.
                let next = gated(&peer, 4, &[(Duration::ZERO, b"\r\n")], || until(&reader));
                assert_eq!(next.unwrap().to_string(), frame(b"next\r\n"));
                peer.shutdown(Shutdown::Write).unwrap();
                let e = read_exact(&[reader.clone(), Value::Int(1)]).unwrap_err();
                assert!(
                    e.starts_with("eof:") && e.contains("buffered_bytes=0"),
                    "{e}"
                );
                close(&[reader]).unwrap();
            });
        }
    }
    #[test]
    fn reader_trickle_cannot_renew_the_call_budget() {
        let _serial = TEST_LOCK.lock().unwrap();
        let exact =
            |reader: &Value| read_exact(&[reader.clone(), Value::Int(3), Value::Int(BUDGET_MS)]);
        // Each byte arrives well within a budget measured from the previous
        // one. Only the call's start decides whether the last is in time.
        for (last, expires) in [(BUDGET, true), (BUDGET - Duration::from_nanos(1), false)] {
            frozen(|| {
                let (stream, peer) = pair();
                let reader = reader(&[stream]).unwrap();
                let trickle = gated(
                    &peer,
                    0,
                    &[
                        (BUDGET / 2, b"x"),
                        (BUDGET - Duration::from_millis(1), b"y"),
                        (last, b"z"),
                    ],
                    || exact(&reader),
                );
                if expires {
                    let e = trickle.unwrap_err();
                    assert!(
                        e.starts_with("timeout:") && e.contains("buffered_bytes=2"),
                        "{e}"
                    );
                    let retried = gated(&peer, 3, &[], || exact(&reader)).unwrap();
                    assert_eq!(retried.to_string(), frame(b"xyz"));
                } else {
                    assert_eq!(trickle.unwrap().to_string(), frame(b"xyz"));
                }
                close(&[reader]).unwrap();
            });
        }
    }
    #[test]
    fn buffer_budget_and_owner_busy_are_bounded() {
        let _serial = TEST_LOCK.lock().unwrap();
        let buffer = Permit::reserve(&BUFFERS, BUFFER_LIMIT, BUFFER_LIMIT).unwrap();
        assert!(Permit::reserve(&BUFFERS, 1, BUFFER_LIMIT).is_err());
        drop(buffer);
        assert_eq!(BUFFERS.load(Ordering::Acquire), 0);
        let listener = listen(&[Value::Int(0)]).unwrap();
        let own = owner(&listener).unwrap();
        let guard = own.lock().unwrap();
        assert!(close(std::slice::from_ref(&listener))
            .unwrap_err()
            .starts_with("busy:"));
        let independent = listen(&[Value::Int(0)]).unwrap();
        close(&[independent]).unwrap();
        drop(guard);
        close(&[listener]).unwrap();
    }
    #[test]
    fn shutdown_closes_aliases_and_clears_weak_tracking() {
        let _serial = TEST_LOCK.lock().unwrap();
        let listener = listen(&[Value::Int(0)]).unwrap();
        shutdown().unwrap();
        assert!(local_addr(std::slice::from_ref(&listener))
            .unwrap_err()
            .starts_with("closed:"));
        close(&[listener]).unwrap();
        assert_eq!(LIVE.load(Ordering::Acquire), 0);
        assert!(OWNERS.get().unwrap().lock().unwrap().is_empty());
    }
    #[test]
    fn transfers_reject_nested_native_socket_authority() {
        let _serial = TEST_LOCK.lock().unwrap();
        let listener = listen(&[Value::Int(0)]).unwrap();
        let nested = Value::ok(Value::array(vec![listener.clone()]));
        assert!(crate::stdlib::concurrent::SerializedValue::from_value(&nested).is_err());
        assert!(crate::stdlib::json::intent_value_to_json_reject(&nested).is_err());
        close(&[listener]).unwrap();
    }
    #[test]
    fn observer_denies_even_when_surrounding_mode_is_normal() {
        let _serial = TEST_LOCK.lock().unwrap();
        let mut interpreter = crate::interpreter::Interpreter::new();
        interpreter.configure_native_test("test_entry");
        interpreter.set_execution_mode(crate::interpreter::ExecutionMode::Normal);
        let source = "import { tcp_listen } from \"std/net\"\nlet alias = tcp_listen\nalias(0)";
        let program = crate::parser::Parser::new(crate::lexer::Lexer::new(source).collect())
            .parse()
            .unwrap();
        assert!(interpreter
            .eval(&program)
            .unwrap_err()
            .to_string()
            .contains("Unsupported native test capability"));
    }
    #[test]
    fn nested_comparator_preserves_capability_and_observer_denial() {
        let _serial = TEST_LOCK.lock().unwrap();
        use crate::interpreter::{ExecutionMode, Interpreter};
        for observer in [false, true] {
            for mode in [
                ExecutionMode::Normal,
                ExecutionMode::Worker,
                ExecutionMode::HotReload,
                ExecutionMode::Job,
                ExecutionMode::UnitTest,
            ] {
                if !observer && mode == ExecutionMode::Normal {
                    continue;
                }
                for expression in [
                    "tcp_listen(0)",
                    "alias(0)",
                    "sort_by([map { \"host\": \"127.0.0.1\" }, 0], alias)",
                    "reduce([alias], [map { \"host\": \"127.0.0.1\" }, 0], sort_by)",
                ] {
                    let mut interpreter = Interpreter::new();
                    if observer {
                        interpreter.configure_native_test("test_entry");
                    }
                    interpreter.set_execution_mode(mode);
                    let source = format!("import {{ tcp_listen }} from \"std/net\"\nimport {{ sort_by }} from \"std/collections\"\nlet alias = tcp_listen\n{expression}");
                    let program =
                        crate::parser::Parser::new(crate::lexer::Lexer::new(&source).collect())
                            .parse()
                            .unwrap();
                    let error = interpreter.eval(&program).unwrap_err().to_string();
                    assert!(
                        error.contains(if observer {
                            "Unsupported native test capability"
                        } else {
                            "requires TcpServer"
                        }),
                        "{mode:?}: {error}"
                    );
                    if observer {
                        assert!(interpreter
                            .native_test_error()
                            .unwrap()
                            .contains("Unsupported native test capability"));
                    }
                    assert_eq!(LIVE.load(Ordering::Acquire), 0);
                }
            }
        }
    }
}
