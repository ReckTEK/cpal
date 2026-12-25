//! One question to a service on the message bus, in as much of the D-Bus protocol as that takes: a connection, one call at a
//! time, numbers and texts.

use std::{
    env, fmt,
    io::{self, ErrorKind, Read},
    os::{
        fd::AsRawFd,
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixStream},
    },
    time::{Duration, Instant},
};

/// How long a whole conversation may take. The question starts a service that is not running yet.
const PATIENCE: Duration = Duration::from_secs(1);
/// The longest message taken from the bus, in bytes; the answers here are a few dozen.
const LONGEST: usize = 1 << 16;
/// How a message says in which order the bytes of its numbers are: as this machine has them.
const BYTE_ORDER: u8 = if cfg!(target_endian = "little") {
    b'l'
} else {
    b'B'
};

const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const BUS: Address = Address {
    name: "org.freedesktop.DBus",
    path: "/org/freedesktop/DBus",
    interface: "org.freedesktop.DBus",
};
const RTKIT: Address = Address {
    name: "org.freedesktop.RealtimeKit1",
    path: "/org/freedesktop/RealtimeKit1",
    interface: "org.freedesktop.RealtimeKit1",
};
const PORTAL: Address = Address {
    name: "org.freedesktop.portal.Desktop",
    path: "/org/freedesktop/portal/desktop",
    interface: "org.freedesktop.portal.Realtime",
};

struct Address {
    name: &'static str,
    path: &'static str,
    interface: &'static str,
}

/// A service that raises the threads of users who may not do it themselves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    /// rtkit, on the system's bus.
    Rtkit,
    /// The desktop portal, on the user's own bus: the way out of a sandbox.
    Portal,
}

impl fmt::Display for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Rtkit => "rtkit",
            Self::Portal => "the desktop portal",
        })
    }
}

/// Connects to the bus a service is on.
///
/// The rule that the engine opens no file and no socket is about where audio comes from; a host of audio devices talks to the
/// system's sound services by nature, and this is one of them.
pub(super) fn connect(service: Service) -> io::Result<UnixStream> {
    let addresses = match service {
        Service::Rtkit => env::var("DBUS_SYSTEM_BUS_ADDRESS")
            .unwrap_or_else(|_| "unix:path=/var/run/dbus/system_bus_socket".to_owned()),
        Service::Portal => env::var("DBUS_SESSION_BUS_ADDRESS")
            .or_else(|_| env::var("XDG_RUNTIME_DIR").map(|dir| format!("unix:path={dir}/bus")))
            .unwrap_or_default(),
    };
    let mut failure = io::Error::new(ErrorKind::NotFound, "there is no message bus");
    for address in addresses.split(';') {
        for part in address.strip_prefix("unix:").unwrap_or_default().split(',') {
            let connected = match part.split_once('=') {
                Some(("path", path)) => UnixStream::connect(path),
                Some(("abstract", name)) => SocketAddr::from_abstract_name(name)
                    .and_then(|address| UnixStream::connect_addr(&address)),
                _ => continue,
            };
            match connected {
                Ok(socket) => return Ok(socket),
                Err(why) => failure = why,
            }
        }
    }
    Err(failure)
}

/// Asks a service to raise a thread of this process, over a connection to its bus. [`raise`](super::raise) makes the
/// connection itself; a test brings one.
pub fn ask(service: Service, bus: UnixStream, thread: i32) -> io::Result<()> {
    let to = match service {
        Service::Rtkit => &RTKIT,
        Service::Portal => &PORTAL,
    };
    let mut bus = Conversation::begin(bus)?;
    let highest = bus.number(to, "MaxRealtimePriority")?;
    let allowed = bus.number(to, "RTTimeUSecMax")?;
    // Whoever watches over the threads here counts on the usual time.
    if allowed < super::RUNAWAY_MICROS as i64 {
        return Err(io::Error::other(format!(
            "it ends a program after only {allowed} µs of work without a sleep"
        )));
    }
    // It refuses a process that has not agreed to be ended.
    super::limit_runaways(true)?;

    let mut body = Writer::default();
    let (method, signature) = match service {
        Service::Rtkit => ("MakeThreadRealtime", "tu"),
        Service::Portal => {
            body.u64(u64::from(std::process::id()));
            ("MakeThreadRealtimeWithPID", "ttu")
        }
    };
    body.u64(u64::from(thread.unsigned_abs()));
    body.u32(u32::try_from(highest).unwrap_or(1).max(1));
    bus.call(to, to.interface, method, signature, &body.0)?;
    Ok(())
}

/// A connection on which calls are made and answered.
struct Conversation {
    socket: UnixStream,
    end: Instant,
    serial: u32,
}

struct Message {
    kind: u8,
    /// Which call it answers.
    answers: u32,
    /// The name of an error.
    error: String,
    body: Vec<u8>,
}

impl Conversation {
    fn begin(socket: UnixStream) -> io::Result<Self> {
        let mut new = Self {
            socket,
            end: Instant::now() + PATIENCE,
            serial: 0,
        };
        // The bus knows the user from the socket; what we say has to agree.
        // SAFETY: takes no arguments and cannot fail.
        let user = unsafe { libc::geteuid() }.to_string();
        let mut hello = "\0AUTH EXTERNAL ".to_owned();
        for digit in user.bytes() {
            hello.push_str(&format!("{digit:02x}"));
        }
        hello.push_str("\r\n");
        new.send(hello.as_bytes())?;
        if !new.line()?.starts_with(b"OK ") {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "the message bus does not let us in",
            ));
        }
        new.send(b"BEGIN\r\n")?;
        new.call(&BUS, BUS.interface, "Hello", "", &[])?;
        Ok(new)
    }

    /// Calls a method and returns the values of the answer.
    fn call(
        &mut self,
        to: &Address,
        interface: &str,
        method: &str,
        signature: &str,
        body: &[u8],
    ) -> io::Result<Vec<u8>> {
        self.serial += 1;
        let mut fields = Writer::default();
        for (code, kind, value) in [
            (1, "o", to.path),
            (2, "s", interface),
            (3, "s", method),
            (6, "s", to.name),
        ] {
            fields.field(code, kind);
            fields.string(value);
        }
        if !signature.is_empty() {
            fields.field(8, "g");
            fields.signature(signature);
        }
        // A call, with no flags, in the first version of the protocol.
        let mut message = Writer(vec![BYTE_ORDER, 1, 0, 1]);
        message.u32(body.len() as u32);
        message.u32(self.serial);
        message.u32(fields.0.len() as u32);
        message.0.extend_from_slice(&fields.0);
        message.align(8);
        message.0.extend_from_slice(body);
        self.send(&message.0)?;
        // The bus also says things of its own accord.
        loop {
            let answer = self.receive()?;
            match answer.kind {
                2 if answer.answers == self.serial => return Ok(answer.body),
                3 if answer.answers == self.serial => return Err(refusal(&answer)),
                _ => {}
            }
        }
    }

    /// A property of a service that is a whole number.
    fn number(&mut self, to: &Address, name: &str) -> io::Result<i64> {
        let mut body = Writer::default();
        body.string(to.interface);
        body.string(name);
        let answer = self.call(to, PROPERTIES, "Get", "ss", &body.0)?;
        let mut values = Reader::new(&answer);
        match values.signature()? {
            "i" => Ok(i64::from(values.u32()? as i32)),
            "x" => values.i64(),
            _ => Err(garbled()),
        }
    }

    fn receive(&mut self) -> io::Result<Message> {
        let mut head = [0u8; 16];
        self.fill(&mut head)?;
        let mut numbers = Reader::new(&head[4..]);
        let body = numbers.u32()? as usize;
        let _serial = numbers.u32()?;
        let fields = numbers.u32()? as usize;
        if head[0] != BYTE_ORDER || body > LONGEST || fields > LONGEST {
            return Err(garbled());
        }
        let padded = fields.next_multiple_of(8);
        let mut rest = vec![0u8; padded + body];
        self.fill(&mut rest)?;
        let mut message = Message {
            kind: head[1],
            answers: 0,
            error: String::new(),
            body: rest.split_off(padded),
        };
        let mut reader = Reader::new(&rest[..fields]);
        while reader.at < fields {
            reader.align(8);
            let code = reader.u8()?;
            match reader.signature()? {
                "s" | "o" => {
                    let text = reader.string()?;
                    if code == 4 {
                        message.error = text.to_owned();
                    }
                }
                "g" => {
                    reader.signature()?;
                }
                "u" => {
                    let number = reader.u32()?;
                    if code == 5 {
                        message.answers = number;
                    }
                }
                _ => return Err(garbled()),
            }
        }
        Ok(message)
    }

    /// One line of the greeting, which comes before the messages.
    fn line(&mut self) -> io::Result<Vec<u8>> {
        let mut line = Vec::new();
        while !line.ends_with(b"\r\n") {
            if line.len() > 512 {
                return Err(garbled());
            }
            let mut byte = [0u8];
            self.fill(&mut byte)?;
            line.push(byte[0]);
        }
        Ok(line)
    }

    /// The time that is left, or the end of our patience.
    fn left(&self) -> io::Result<Duration> {
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(no_answer())
        } else {
            Ok(left)
        }
    }

    fn send(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            self.socket.set_write_timeout(Some(self.left()?))?;
            // SAFETY: the socket and the bytes are live for the call. The flag makes a bus that has hung up an error here;
            // otherwise it would be a signal that ends a program that does not expect it.
            let sent = unsafe {
                libc::send(
                    self.socket.as_raw_fd(),
                    bytes.as_ptr().cast(),
                    bytes.len(),
                    libc::MSG_NOSIGNAL,
                )
            };
            match usize::try_from(sent) {
                Ok(sent) => bytes = &bytes[sent..],
                Err(_) => go_on_after(io::Error::last_os_error())?,
            }
        }
        Ok(())
    }

    fn fill(&mut self, mut room: &mut [u8]) -> io::Result<()> {
        while !room.is_empty() {
            self.socket.set_read_timeout(Some(self.left()?))?;
            match self.socket.read(room) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "the message bus hung up",
                    ));
                }
                Ok(count) => room = &mut room[count..],
                Err(why) => go_on_after(why)?,
            }
        }
        Ok(())
    }
}

/// An interruption is no failure, and a socket whose time is up says that it would block.
fn go_on_after(why: io::Error) -> io::Result<()> {
    match why.kind() {
        ErrorKind::Interrupted => Ok(()),
        ErrorKind::WouldBlock => Err(no_answer()),
        _ => Err(why),
    }
}

fn no_answer() -> io::Error {
    io::Error::new(ErrorKind::TimedOut, "no answer in time")
}

fn garbled() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        "the message bus sent something else than expected",
    )
}

/// What a service said against it: its words for people, if it has any, or the name of the error.
fn refusal(answer: &Message) -> io::Error {
    let words = Reader::new(&answer.body).string().unwrap_or_default();
    let why = if words.is_empty() {
        answer.error.as_str()
    } else {
        words
    };
    io::Error::new(ErrorKind::PermissionDenied, why.to_owned())
}

/// Values one after another, each on a multiple of its own size.
#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    fn align(&mut self, to: usize) {
        self.0.resize(self.0.len().next_multiple_of(to), 0);
    }

    fn u32(&mut self, value: u32) {
        self.align(4);
        self.0.extend_from_slice(&value.to_ne_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.align(8);
        self.0.extend_from_slice(&value.to_ne_bytes());
    }

    fn string(&mut self, text: &str) {
        self.u32(text.len() as u32);
        self.0.extend_from_slice(text.as_bytes());
        self.0.push(0);
    }

    fn signature(&mut self, text: &str) {
        self.0.push(text.len() as u8);
        self.0.extend_from_slice(text.as_bytes());
        self.0.push(0);
    }

    /// Begins a field of a message's head; its value comes next.
    fn field(&mut self, code: u8, kind: &str) {
        self.align(8);
        self.0.push(code);
        self.signature(kind);
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn align(&mut self, to: usize) {
        self.at = self.at.next_multiple_of(to);
    }

    fn take(&mut self, count: usize) -> io::Result<&'a [u8]> {
        let taken = self
            .bytes
            .get(self.at..)
            .and_then(|rest| rest.get(..count))
            .ok_or_else(garbled)?;
        self.at += count;
        Ok(taken)
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> io::Result<u32> {
        self.align(4);
        let mut bytes = [0; 4];
        bytes.copy_from_slice(self.take(4)?);
        Ok(u32::from_ne_bytes(bytes))
    }

    fn i64(&mut self) -> io::Result<i64> {
        self.align(8);
        let mut bytes = [0; 8];
        bytes.copy_from_slice(self.take(8)?);
        Ok(i64::from_ne_bytes(bytes))
    }

    /// A text of a known length and the zero after it.
    fn text(&mut self, length: usize) -> io::Result<&'a str> {
        let text = std::str::from_utf8(self.take(length)?).map_err(|_| garbled())?;
        self.take(1)?;
        Ok(text)
    }

    fn string(&mut self) -> io::Result<&'a str> {
        let length = self.u32()?;
        self.text(length as usize)
    }

    fn signature(&mut self) -> io::Result<&'a str> {
        let length = self.u8()?;
        self.text(usize::from(length))
    }
}
