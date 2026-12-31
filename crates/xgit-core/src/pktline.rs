//! Packets: the frames of the transport protocols and of long-running filters. Four hexadecimal
//! digits give the length of a packet including themselves; the lengths 0 to 2 are markers.
//!
//! Ported from upstream `pkt-line.c`.

use std::io::{self, Read, Write};

use crate::error::{errno_text, message};
use crate::trace;

pub(crate) mod sideband;

/// The longest packet, including its length.
pub const MAX_PACKET: usize = 65520;
/// The most data one packet holds.
pub const MAX_DATA: usize = MAX_PACKET - LENGTH_SIZE;

const LENGTH_SIZE: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Packet {
    /// May be empty.
    Data(Vec<u8>),
    /// `0000`, the end of a message.
    Flush,
    /// `0001`, the end of a section of a message.
    Delim,
    /// `0002`, the end of a response over a stateless connection.
    ResponseEnd,
}

#[derive(Debug)]
pub enum ReadError {
    /// The input ended, between two packets or within one; upstream does not tell these apart.
    Closed,
    /// The length is not a number.
    Digits([u8; LENGTH_SIZE]),
    /// No packet has this length.
    Length(usize),
    Io(io::Error),
}

impl ReadError {
    /// What upstream prints.
    pub fn message(&self) -> Vec<u8> {
        match self {
            Self::Closed => b"the remote end hung up unexpectedly".to_vec(),
            Self::Digits(digits) => {
                let end = digits.iter().position(|&byte| byte == 0).unwrap_or(digits.len());
                message([&"protocol error: bad line length character: " as _, &&digits[..end] as _])
            }
            // Upstream has subtracted the size of the length from those it finds too long.
            Self::Length(length) => {
                let shown = if *length > MAX_PACKET { length - LENGTH_SIZE } else { *length };
                format!("protocol error: bad line length {shown}").into_bytes()
            }
            Self::Io(error) => format!("read error: {}", errno_text(error)).into_bytes(),
        }
    }
}

#[derive(Debug)]
pub enum WriteError {
    /// More than [`MAX_DATA`]. Nothing was written.
    TooLong,
    Io(io::Error),
}

impl WriteError {
    /// What upstream `packet_write` prints.
    pub fn message(&self) -> Vec<u8> {
        match self {
            Self::TooLong => b"packet write failed - data exceeds max packet size".to_vec(),
            Self::Io(error) => format!("packet write failed: {}", errno_text(error)).into_bytes(),
        }
    }
}

/// Reads one packet and nothing after it. Upstream `packet_read_with_status`.
pub fn read(input: &mut impl Read) -> Result<Packet, ReadError> {
    read_inner(input, false)
}

fn find_packfile_uri_path(buffer: &[u8]) -> Option<usize> {
    let start = 1usize;
    let rest = buffer.get(start..)?;
    let hex = rest.iter().take_while(|byte| byte.is_ascii_hexdigit()).count();
    if !(hex == 40 || hex == 64) || rest.get(hex) != Some(&b' ') {
        return None;
    }
    let after_hash = rest.get(hex + 1..)?;
    let mark = after_hash.windows(3).position(|window| window == b"://")?;
    let after_scheme = &after_hash[mark + 3..];
    let slash = after_scheme.iter().position(|&byte| byte == b'/')?;
    if slash + 1 >= after_scheme.len() {
        return None;
    }
    Some(start + hex + 1 + mark + 3 + slash + 1)
}

fn trace_read(data: &[u8], redact_uri_path: bool) {
    if redact_uri_path
        && let Some(at) = find_packfile_uri_path(data)
    {
        let mut redacted = data[..at].to_vec();
        redacted.extend_from_slice(b"<redacted>");
        trace::packet_trace(&redacted, false);
        return;
    }
    trace::packet_trace(data, false);
}

fn read_inner(input: &mut impl Read, redact_uri_path: bool) -> Result<Packet, ReadError> {
    let mut digits = [0; LENGTH_SIZE];
    fill(input, &mut digits)?;
    let digit = |byte: u8| char::from(byte).to_digit(16).map(|digit| digit as usize);
    let length = digits.iter().try_fold(0, |length, &byte| Some(length * 16 + digit(byte)?));
    match length.ok_or(ReadError::Digits(digits))? {
        0 => {
            trace::packet_trace(b"0000", false);
            Ok(Packet::Flush)
        }
        1 => {
            trace::packet_trace(b"0001", false);
            Ok(Packet::Delim)
        }
        2 => {
            trace::packet_trace(b"0002", false);
            Ok(Packet::ResponseEnd)
        }
        length @ LENGTH_SIZE..=MAX_PACKET => {
            let mut data = vec![0; length - LENGTH_SIZE];
            fill(input, &mut data)?;
            trace_read(&data, redact_uri_path);
            Ok(Packet::Data(data))
        }
        length => Err(ReadError::Length(length)),
    }
}

fn fill(input: &mut impl Read, buffer: &mut [u8]) -> Result<(), ReadError> {
    input.read_exact(buffer).map_err(|error| match error.kind() {
        io::ErrorKind::UnexpectedEof => ReadError::Closed,
        _ => ReadError::Io(error),
    })
}

/// Reads one packet as a line, without its newline. `None` for any marker and for an empty line.
/// Upstream `packet_read_line`.
pub fn read_line(input: &mut impl Read) -> Result<Option<Vec<u8>>, ReadError> {
    let Packet::Data(mut line) = read(input)? else { return Ok(None) };
    line.pop_if(|last| *last == b'\n');
    Ok(Some(line).filter(|line| !line.is_empty()))
}

/// Joins the data of all packets up to a marker or an empty packet. Upstream
/// `read_packetized_to_strbuf`.
pub fn read_data(input: &mut impl Read) -> Result<Vec<u8>, ReadError> {
    let mut joined = Vec::new();
    loop {
        match read(input)? {
            Packet::Data(data) if !data.is_empty() => joined.extend_from_slice(&data),
            _ => return Ok(joined),
        }
    }
}

/// Upstream `packet_write`.
pub fn write(output: &mut impl Write, data: &[u8]) -> Result<(), WriteError> {
    if data.len() > MAX_DATA {
        return Err(WriteError::TooLong);
    }
    trace::packet_trace(data, true);
    let length = format!("{:04x}", data.len() + LENGTH_SIZE);
    output.write_all(length.as_bytes()).and_then(|()| output.write_all(data)).map_err(WriteError::Io)
}

/// Writes data of any size as packets; none if it is empty. Upstream
/// `write_packetized_from_buf_no_flush`.
pub fn write_data(output: &mut impl Write, data: &[u8]) -> Result<(), WriteError> {
    data.chunks(MAX_DATA).try_for_each(|chunk| write(output, chunk))
}

pub fn write_flush(output: &mut impl Write) -> io::Result<()> {
    trace::packet_trace(b"0000", true);
    output.write_all(b"0000")
}

pub fn write_delim(output: &mut impl Write) -> io::Result<()> {
    trace::packet_trace(b"0001", true);
    output.write_all(b"0001")
}

pub fn write_response_end(output: &mut impl Write) -> io::Result<()> {
    trace::packet_trace(b"0002", true);
    output.write_all(b"0002")
}

/// One packet as a line reader sees it. Upstream `enum packet_read_status` with the
/// newline chomped and an end of input instead of an error, for a gentle reader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadStatus {
    /// A data packet with its trailing newline removed; it may be empty.
    Normal(Vec<u8>),
    Flush,
    Delim,
    ResponseEnd,
    /// The input ended, between packets or within one.
    Eof,
}

/// Reads packets as lines, remembering one peeked packet. Upstream `struct packet_reader`.
#[derive(Debug)]
pub struct Reader<R: Read> {
    input: R,
    cached: Option<Result<ReadStatus, crate::Error>>,
    /// The hash algorithm of the other side, once its advertisement names it.
    pub hash: crate::oid::HashKind,
    /// Whether an `ERR` packet ends the command with its message.
    pub die_on_err: bool,
    /// Whether every packet's first byte is a sideband designator.
    use_sideband: bool,
    sideband_display: Option<sideband::SidebandDisplay>,
    sideband_scratch: Vec<u8>,
    /// Whether packet traces hide the path of a packfile URI.
    pub redact_uri_path: bool,
}

impl<R: Read> Reader<R> {
    pub fn new(input: R, hash: crate::oid::HashKind) -> Self {
        Self {
            input,
            cached: None,
            hash,
            die_on_err: false,
            use_sideband: false,
            sideband_display: None,
            sideband_scratch: Vec::new(),
            redact_uri_path: false,
        }
    }

    /// Treats each packet's first byte as a sideband designator and displays band 2 through
    /// `display`. Upstream `PACKET_READ_USE_SIDEBAND`.
    pub(crate) fn enter_sideband(&mut self, display: sideband::SidebandDisplay) {
        self.use_sideband = true;
        self.sideband_display = Some(display);
    }

    fn finish_sideband(&mut self) -> Result<(), crate::Error> {
        let (Some(display), true) = (self.sideband_display.as_ref(), self.use_sideband) else {
            return Ok(());
        };
        let mut stderr = std::io::stderr().lock();
        display.finish(&mut self.sideband_scratch, &mut stderr)
    }

    fn read_raw(&mut self) -> Result<ReadStatus, crate::Error> {
        loop {
            match read_inner(&mut self.input, self.redact_uri_path) {
                Ok(Packet::Data(mut data)) => {
                    if self.use_sideband {
                        if data.is_empty() {
                            continue;
                        }
                        let band = data[0];
                        match band {
                            1 => data = data[1..].to_vec(),
                            2 => {
                                let Some(display) = self.sideband_display.as_ref() else {
                                    return Err(crate::Error::fatal(
                                        "sideband display is not configured",
                                    ));
                                };
                                let mut stderr = std::io::stderr().lock();
                                display.show_band2(
                                    &data[1..],
                                    &mut self.sideband_scratch,
                                    &mut stderr,
                                )?;
                                continue;
                            }
                            3 => {
                                let mut text = b"remote error: ".to_vec();
                                text.extend_from_slice(&data[1..]);
                                return Err(crate::Error::fatal(text));
                            }
                            other => {
                                return Err(crate::Error::fatal(format!(
                                    "invalid sideband channel {other}"
                                )));
                            }
                        }
                    }
                    if data.last() == Some(&b'\n') {
                        data.pop();
                    }
                    if self.die_on_err && data.starts_with(b"ERR ") {
                        return Err(crate::Error::fatal(message([
                            &"remote error: " as _,
                            &&data[4..] as _,
                        ])));
                    }
                    return Ok(ReadStatus::Normal(data));
                }
                Ok(Packet::Flush) => {
                    self.finish_sideband()?;
                    return Ok(ReadStatus::Flush);
                }
                Ok(Packet::Delim) => {
                    self.finish_sideband()?;
                    return Ok(ReadStatus::Delim);
                }
                Ok(Packet::ResponseEnd) => {
                    self.finish_sideband()?;
                    return Ok(ReadStatus::ResponseEnd);
                }
                Err(ReadError::Closed) => {
                    self.finish_sideband()?;
                    return Ok(ReadStatus::Eof);
                }
                Err(error) => return Err(crate::Error::fatal(error.message())),
            }
        }
    }

    pub fn input_mut(&mut self) -> &mut R {
        &mut self.input
    }

    pub fn read(&mut self) -> Result<ReadStatus, crate::Error> {
        if let Some(cached) = self.cached.take() {
            return cached;
        }
        self.read_raw()
    }

    pub fn peek(&mut self) -> Result<ReadStatus, crate::Error> {
        if self.cached.is_none() {
            let status = self.read_raw();
            self.cached = Some(status.clone());
        }
        self.cached.clone().unwrap_or(Ok(ReadStatus::Eof))
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_round_trip() {
        let mut wire = Vec::new();
        write(&mut wire, b"a\n").unwrap();
        write(&mut wire, b"").unwrap();
        write_delim(&mut wire).unwrap();
        write_response_end(&mut wire).unwrap();
        write_flush(&mut wire).unwrap();
        assert_eq!(wire, b"0006a\n0004000100020000");
        let mut input = wire.as_slice();
        let packets: Vec<Packet> = std::iter::from_fn(|| read(&mut input).ok()).collect();
        let data = |text: &[u8]| Packet::Data(text.to_vec());
        assert_eq!(packets, [data(b"a\n"), data(b""), Packet::Delim, Packet::ResponseEnd, Packet::Flush]);
        assert!(matches!(read(&mut input), Err(ReadError::Closed)));
    }

    #[test]
    fn lengths_are_checked() {
        let fail = |wire: &[u8]| read(&mut &wire[..]).unwrap_err();
        assert!(matches!(fail(b"+004"), ReadError::Digits(_)));
        assert!(matches!(fail(b"0003"), ReadError::Length(3)));
        assert!(matches!(fail(b"fff1"), ReadError::Length(65521)));
        assert!(matches!(fail(b"00"), ReadError::Closed));
        assert!(matches!(fail(b"0008abc"), ReadError::Closed));
        assert_eq!(fail(b"#!/b").message(), b"protocol error: bad line length character: #!/b");
        assert_eq!(fail(b"0003").message(), b"protocol error: bad line length 3");

        let mut wire = Vec::new();
        assert!(matches!(write(&mut wire, &vec![b'x'; MAX_DATA + 1]), Err(WriteError::TooLong)));
        assert!(wire.is_empty());
        write(&mut wire, &vec![b'x'; MAX_DATA]).unwrap();
        assert!(wire.starts_with(b"fff0x"));
        assert_eq!(read(&mut wire.as_slice()).unwrap(), Packet::Data(vec![b'x'; MAX_DATA]));
    }

    #[test]
    fn lines_and_long_data() {
        let line = |wire: &[u8]| read_line(&mut &wire[..]).unwrap();
        assert_eq!(line(b"0007ab\n"), Some(b"ab".to_vec()));
        assert_eq!(line(b"0006ab"), Some(b"ab".to_vec()));
        for wire in [&b"0005\n"[..], b"0004", b"0000", b"0001", b"0002"] {
            assert_eq!(line(wire), None);
        }
        let data = vec![b'y'; MAX_DATA * 2 + 1];
        let mut wire = Vec::new();
        write_data(&mut wire, &data).unwrap();
        write_flush(&mut wire).unwrap();
        assert_eq!(wire.len(), data.len() + 4 * 4);
        assert_eq!(read_data(&mut wire.as_slice()).unwrap(), data);
    }
}
