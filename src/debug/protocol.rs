//! Wire formats of the two protocols the debugger speaks: JDWP to the JVM and DAP
//! to the editor. Everything read from a socket is bounded and checked.

#![allow(
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::too_many_arguments,
    clippy::if_same_then_else,
    clippy::manual_inspect,
    clippy::manual_is_multiple_of,
    clippy::manual_strip,
    clippy::manual_unwrap_or_default,
    clippy::map_identity,
    clippy::match_like_matches_macro,
    clippy::needless_question_mark,
    clippy::needless_return,
    clippy::single_match,
    clippy::useless_conversion,
    clippy::useless_format,
    clippy::wrong_self_convention,
    clippy::bool_comparison,
    clippy::drain_collect,
    clippy::identity_op,
    clippy::io_other_error
)]
use std::fs;
use std::io::{self, Read, Write};

pub const MAX_PACKET: usize = 64 * 1024 * 1024;
pub const MAX_DAP: usize = 32 * 1024 * 1024;
const MAX_HEADER: usize = 16 * 1024;

pub const HANDSHAKE: &[u8; 14] = b"JDWP-Handshake";

/// Sizes of the identifiers in the connected VM.
#[derive(Clone, Copy, Debug)]
pub struct IdSizes {
    pub field: usize,
    pub method: usize,
    pub object: usize,
    pub ref_type: usize,
    pub frame: usize,
}

impl Default for IdSizes {
    fn default() -> Self {
        Self {
            field: 8,
            method: 8,
            object: 8,
            ref_type: 8,
            frame: 8,
        }
    }
}

#[derive(Debug, Clone)]
pub struct JdwpError {
    pub message: String,
}

impl JdwpError {
    pub fn new(_code: u16, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

pub type JdwpResult<T> = Result<T, JdwpError>;

/// A JDWP error code with the message a user can act on.
pub fn jdwp_error_text(code: u16) -> String {
    let text = match code {
        0 => "no error",
        10 => "invalid thread",
        11 => "invalid thread group",
        12 => "invalid priority",
        13 => "thread not suspended",
        14 => "thread suspended",
        15 => "thread not alive",
        20 => "invalid object",
        21 => "invalid class",
        22 => "class not prepared",
        23 => "invalid method",
        24 => "invalid location",
        25 => "invalid field",
        30 => "invalid frame",
        31 => "no more frames",
        32 => "opaque frame",
        33 => "not current frame",
        34 => "type mismatch",
        35 => "invalid slot",
        40 => "duplicate",
        41 => "not found",
        42 => "invalid module",
        50 => "invalid monitor",
        51 => "not monitor owner",
        52 => "interrupt",
        60 => "invalid class format",
        61 => "circular class definition",
        62 => "fails verification",
        63 => "add method not implemented",
        64 => "schema change not implemented",
        65 => "invalid typestate",
        66 => "hierarchy change not implemented",
        67 => "delete method not implemented",
        68 => "unsupported version",
        69 => "names do not match",
        70 => "class modifiers change not implemented",
        71 => "method modifiers change not implemented",
        72 => "class attribute change not implemented",
        99 => "not implemented",
        100 => "null pointer",
        101 => "absent information",
        102 => "invalid event type",
        103 => "illegal argument",
        110 => "out of memory",
        111 => "access denied",
        112 => "VM dead",
        113 => "internal error",
        115 => "unattached thread",
        500 => "invalid tag",
        502 => "already invoking",
        503 => "invalid index",
        504 => "invalid length",
        506 => "invalid string",
        507 => "invalid class loader",
        508 => "invalid array",
        509 => "transport load",
        510 => "transport init",
        511 => "native method",
        512 => "invalid count",
        _ => return format!("JDWP error {code}"),
    };
    text.to_owned()
}

/// Big-endian reader over a length-delimited buffer.
pub struct Cursor<'a> {
    data: &'a [u8],
    at: usize,
    sizes: IdSizes,
}

impl<'a> Cursor<'a> {
    pub fn new(data: &'a [u8], sizes: IdSizes) -> Self {
        Self { data, at: 0, sizes }
    }

    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.at)
    }

    pub fn u8(&mut self) -> JdwpResult<u8> {
        let value = *self
            .data
            .get(self.at)
            .ok_or_else(|| JdwpError::new(0, "truncated JDWP data"))?;
        self.at += 1;
        Ok(value)
    }

    pub fn bool(&mut self) -> JdwpResult<bool> {
        Ok(self.u8()? != 0)
    }

    pub fn u16(&mut self) -> JdwpResult<u16> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    pub fn u32(&mut self) -> JdwpResult<u32> {
        let bytes = self.take(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    pub fn i32(&mut self) -> JdwpResult<i32> {
        Ok(self.u32()? as i32)
    }

    pub fn u64(&mut self) -> JdwpResult<u64> {
        let bytes = self.take(8)?;
        let mut out = [0u8; 8];
        out.copy_from_slice(bytes);
        Ok(u64::from_be_bytes(out))
    }

    pub fn i64(&mut self) -> JdwpResult<i64> {
        Ok(self.u64()? as i64)
    }

    fn take(&mut self, len: usize) -> JdwpResult<&'a [u8]> {
        let end = self
            .at
            .checked_add(len)
            .filter(|end| *end <= self.data.len())
            .ok_or_else(|| JdwpError::new(0, "truncated JDWP data"))?;
        let slice = &self.data[self.at..end];
        self.at = end;
        Ok(slice)
    }

    fn id_width(&mut self, width: usize) -> JdwpResult<u64> {
        if width == 0 || width > 8 {
            return Err(JdwpError::new(0, "unsupported identifier size"));
        }
        let bytes = self.take(width)?;
        let mut value = 0u64;
        for byte in bytes {
            value = (value << 8) | u64::from(*byte);
        }
        Ok(value)
    }

    pub fn object_id(&mut self) -> JdwpResult<u64> {
        self.id_width(self.sizes.object)
    }

    pub fn ref_type_id(&mut self) -> JdwpResult<u64> {
        self.id_width(self.sizes.ref_type)
    }

    pub fn method_id(&mut self) -> JdwpResult<u64> {
        self.id_width(self.sizes.method)
    }

    pub fn field_id(&mut self) -> JdwpResult<u64> {
        self.id_width(self.sizes.field)
    }

    pub fn frame_id(&mut self) -> JdwpResult<u64> {
        self.id_width(self.sizes.frame)
    }

    pub fn string(&mut self) -> JdwpResult<String> {
        let len = self.u32()? as usize;
        if len > self.remaining() {
            return Err(JdwpError::new(0, "invalid string length"));
        }
        let bytes = self.take(len)?;
        Ok(decode_modified_utf8(bytes))
    }

    pub fn value(&mut self, tag: u8) -> JdwpResult<Value> {
        Ok(match tag {
            b'V' => Value::Void,
            b'Z' => Value::Bool(self.u8()? != 0),
            b'B' => Value::Byte(self.u8()? as i8),
            b'C' => Value::Char(self.u16()?),
            b'S' => Value::Short(self.u16()? as i16),
            b'I' => Value::Int(self.i32()?),
            b'J' => Value::Long(self.i64()?),
            b'F' => Value::Float(f32::from_bits(self.u32()?)),
            b'D' => Value::Double(f64::from_bits(self.u64()?)),
            b'L' | b'[' | b's' | b't' | b'g' | b'c' | b'l' => {
                let id = self.object_id()?;
                if id == 0 {
                    Value::Null
                } else {
                    Value::Obj { tag, id }
                }
            }
            other => return Err(JdwpError::new(0, format!("unknown JDWP value tag {other}"))),
        })
    }

    pub fn tagged_value(&mut self) -> JdwpResult<Value> {
        let tag = self.u8()?;
        self.value(tag)
    }

    pub fn location(&mut self) -> JdwpResult<Location> {
        let type_tag = self.u8()?;
        let class_id = self.ref_type_id()?;
        let method_id = self.method_id()?;
        let index = self.u64()?;
        Ok(Location {
            type_tag,
            class_id,
            method_id,
            index,
        })
    }
}

/// Big-endian writer for JDWP command data and DAP structures.
pub struct Builder {
    data: Vec<u8>,
    sizes: IdSizes,
}

impl Builder {
    pub fn new(sizes: IdSizes) -> Self {
        Self {
            data: Vec::new(),
            sizes,
        }
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.data
    }

    pub fn u8(&mut self, value: u8) -> &mut Self {
        self.data.push(value);
        self
    }

    pub fn bool(&mut self, value: bool) -> &mut Self {
        self.u8(u8::from(value))
    }

    pub fn u16(&mut self, value: u16) -> &mut Self {
        self.data.extend_from_slice(&value.to_be_bytes());
        self
    }

    pub fn u32(&mut self, value: u32) -> &mut Self {
        self.data.extend_from_slice(&value.to_be_bytes());
        self
    }

    pub fn i32(&mut self, value: i32) -> &mut Self {
        self.u32(value as u32)
    }

    pub fn u64(&mut self, value: u64) -> &mut Self {
        self.data.extend_from_slice(&value.to_be_bytes());
        self
    }

    pub fn i64(&mut self, value: i64) -> &mut Self {
        self.u64(value as u64)
    }

    fn id(&mut self, value: u64, width: usize) -> &mut Self {
        let width = width.clamp(1, 8);
        for shift in (0..width).rev() {
            self.data.push((value >> (shift * 8)) as u8);
        }
        self
    }

    pub fn object_id(&mut self, value: u64) -> &mut Self {
        self.id(value, self.sizes.object)
    }

    pub fn ref_type_id(&mut self, value: u64) -> &mut Self {
        self.id(value, self.sizes.ref_type)
    }

    pub fn method_id(&mut self, value: u64) -> &mut Self {
        self.id(value, self.sizes.method)
    }

    pub fn field_id(&mut self, value: u64) -> &mut Self {
        self.id(value, self.sizes.field)
    }

    pub fn frame_id(&mut self, value: u64) -> &mut Self {
        self.id(value, self.sizes.frame)
    }

    pub fn string(&mut self, text: &str) -> &mut Self {
        let bytes = encode_modified_utf8(text);
        self.u32(bytes.len() as u32);
        self.data.extend_from_slice(&bytes);
        self
    }

    pub fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.data.extend_from_slice(bytes);
        self
    }

    pub fn value(&mut self, value: &Value) -> &mut Self {
        match value {
            Value::Void => self.u8(b'V'),
            Value::Bool(v) => self.u8(b'Z').u8(u8::from(*v)),
            Value::Byte(v) => self.u8(b'B').u8(*v as u8),
            Value::Char(v) => self.u8(b'C').u16(*v),
            Value::Short(v) => self.u8(b'S').u16(*v as u16),
            Value::Int(v) => self.u8(b'I').i32(*v),
            Value::Long(v) => self.u8(b'J').i64(*v),
            Value::Float(v) => self.u8(b'F').u32(v.to_bits()),
            Value::Double(v) => self.u8(b'D').u64(v.to_bits()),
            Value::Null => self.u8(b'L').object_id(0),
            Value::Obj { tag, id } => self.u8(*tag).object_id(*id),
        }
    }

    pub fn untagged(&mut self, tag: u8, value: &Value) -> JdwpResult<&mut Self> {
        match (tag, value) {
            (b'Z', Value::Bool(v)) => {
                self.u8(u8::from(*v));
            }
            (b'B', Value::Byte(v)) => {
                self.u8(*v as u8);
            }
            (b'C', Value::Char(v)) => {
                self.u16(*v);
            }
            (b'S', Value::Short(v)) => {
                self.u16(*v as u16);
            }
            (b'I', Value::Int(v)) => {
                self.i32(*v);
            }
            (b'J', Value::Long(v)) => {
                self.i64(*v);
            }
            (b'F', Value::Float(v)) => {
                self.u32(v.to_bits());
            }
            (b'D', Value::Double(v)) => {
                self.u64(v.to_bits());
            }
            (b'L' | b'[' | b's' | b't' | b'g' | b'c' | b'l', Value::Obj { id, .. }) => {
                self.object_id(*id);
            }
            (b'L' | b'[' | b's' | b't' | b'g' | b'c' | b'l', Value::Null) => {
                self.object_id(0);
            }
            _ => return Err(JdwpError::new(0, "value does not match parameter type")),
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location {
    pub type_tag: u8,
    pub class_id: u64,
    pub method_id: u64,
    pub index: u64,
}

/// A value read from or sent to the debuggee. Object tags keep the JDWP tag (`L` for
/// objects, `[` for arrays, `s` for strings) when known.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Void,
    Bool(bool),
    Byte(i8),
    Char(u16),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    Null,
    Obj { tag: u8, id: u64 },
}

impl Value {
    pub fn object_id(&self) -> Option<u64> {
        match self {
            Value::Obj { id, .. } => Some(*id),
            _ => None,
        }
    }

    pub fn bool_of(&self) -> Option<bool> {
        match self {
            Value::Bool(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        Some(match self {
            Value::Byte(v) => i64::from(*v),
            Value::Short(v) => i64::from(*v),
            Value::Char(v) => i64::from(*v),
            Value::Int(v) => i64::from(*v),
            Value::Long(v) => *v,
            _ => return None,
        })
    }

    pub fn as_f64(&self) -> Option<f64> {
        Some(match self {
            Value::Float(v) => f64::from(*v),
            Value::Double(v) => *v,
            Value::Byte(v) => f64::from(*v),
            Value::Short(v) => f64::from(*v),
            Value::Char(v) => f64::from(*v),
            Value::Int(v) => f64::from(*v),
            Value::Long(v) => *v as f64,
            _ => return None,
        })
    }
}

pub fn decode_modified_utf8(bytes: &[u8]) -> String {
    // Most strings in a JVM are ordinary UTF-8; fall back to the modified UTF-8
    // encoding (two-byte NUL and surrogate pairs) only when needed.
    if let Ok(text) = std::str::from_utf8(bytes) {
        if !bytes.contains(&0) {
            return text.to_owned();
        }
    }
    let mut units = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let a = bytes[i];
        if a & 0x80 == 0 {
            units.push(u16::from(a));
            i += 1;
        } else if a & 0xE0 == 0xC0 && i + 1 < bytes.len() {
            let b = bytes[i + 1];
            units.push((u16::from(a & 0x1F) << 6) | u16::from(b & 0x3F));
            i += 2;
        } else if a & 0xF0 == 0xE0 && i + 2 < bytes.len() {
            let b = bytes[i + 1];
            let c = bytes[i + 2];
            units.push(
                (u16::from(a & 0x0F) << 12) | (u16::from(b & 0x3F) << 6) | u16::from(c & 0x3F),
            );
            i += 3;
        } else {
            units.push(0xFFFD);
            i += 1;
        }
    }
    char::decode_utf16(units)
        .map(|c| c.unwrap_or('\u{FFFD}'))
        .collect()
}

pub fn encode_modified_utf8(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    for unit in text.encode_utf16() {
        match unit {
            0 => {
                out.push(0xC0);
                out.push(0x80);
            }
            1..=0x7F => out.push(unit as u8),
            0x80..=0x7FF => {
                out.push(0xC0 | ((unit >> 6) as u8));
                out.push(0x80 | ((unit & 0x3F) as u8));
            }
            _ => {
                out.push(0xE0 | ((unit >> 12) as u8));
                out.push(0x80 | (((unit >> 6) & 0x3F) as u8));
                out.push(0x80 | ((unit & 0x3F) as u8));
            }
        }
    }
    out
}

/// A connection to a JVM speaking JDWP. Writes are serialized by the one session
/// thread that owns this value; a reader thread pushes packets into the session queue.
pub struct JdwpWriter {
    stream: std::net::TcpStream,
    pub sizes: IdSizes,
    next_id: i32,
}

impl JdwpWriter {
    pub fn new(stream: std::net::TcpStream, sizes: IdSizes, next_id: i32) -> Self {
        Self {
            stream,
            sizes,
            next_id,
        }
    }

    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    pub fn allocate_id(&mut self) -> i32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    pub fn send_command(
        &mut self,
        id: i32,
        command_set: u8,
        command: u8,
        data: &[u8],
    ) -> io::Result<()> {
        let length = 11usize
            .checked_add(data.len())
            .filter(|len| *len <= MAX_PACKET)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "packet too large"))?;
        let mut packet = Vec::with_capacity(length);
        packet.extend_from_slice(&(length as u32).to_be_bytes());
        packet.extend_from_slice(&id.to_be_bytes());
        packet.push(0);
        packet.push(command_set);
        packet.push(command);
        packet.extend_from_slice(data);
        self.stream.write_all(&packet)?;
        self.stream.flush()
    }
}

/// Reads one JDWP packet from the stream. The length is checked before allocating.
pub fn read_jdwp_packet(stream: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 11];
    let mut filled = 0;
    while filled < header.len() {
        let read = stream.read(&mut header[filled..])?;
        if read == 0 {
            if filled == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short JDWP header",
            ));
        }
        filled += read;
    }
    let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if !(11..=MAX_PACKET).contains(&length) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid JDWP packet length",
        ));
    }
    let mut body = vec![0u8; length - 11];
    stream.read_exact(&mut body)?;
    let mut packet = Vec::with_capacity(length);
    packet.extend_from_slice(&header);
    packet.extend_from_slice(&body);
    Ok(Some(packet))
}

/// Reads the handshake from a JDWP connection with a deadline.
pub fn jdwp_handshake(stream: &mut std::net::TcpStream) -> io::Result<()> {
    stream.set_nodelay(true).ok();
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(std::time::Duration::from_secs(10)))?;
    stream.write_all(HANDSHAKE)?;
    stream.flush()?;
    let mut reply = [0u8; 14];
    stream.read_exact(&mut reply)?;
    if &reply != HANDSHAKE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the JDWP handshake was not answered",
        ));
    }
    // Long reads during normal operation wait for events; the reader thread blocks on
    // the socket, so no read timeout may fire while the VM is simply running.
    stream.set_read_timeout(None)?;
    Ok(())
}

/// Reads a DAP frame from a buffered stream. Returns None on a clean end of stream.
pub fn read_dap_frame(stream: &mut impl io::BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut length: Option<usize> = None;
    let mut header_bytes = 0usize;
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = read_limited_line(stream, &mut line, 1024)?;
        if read == 0 {
            if header_bytes == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete DAP header",
            ));
        }
        header_bytes += read;
        if header_bytes > MAX_HEADER {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "DAP headers too large",
            ));
        }
        let text = String::from_utf8_lossy(&line);
        let trimmed = text.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                let parsed = value.trim().parse::<usize>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "bad Content-Length")
                })?;
                if parsed > MAX_DAP {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "DAP body too large",
                    ));
                }
                length = Some(parsed);
            }
        }
    }
    let Some(length) = length else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing Content-Length",
        ));
    };
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body)?;
    Ok(Some(body))
}

fn read_limited_line(
    stream: &mut impl io::BufRead,
    out: &mut Vec<u8>,
    limit: usize,
) -> io::Result<usize> {
    let mut total = 0;
    loop {
        let available = stream.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        let mut consumed = 0;
        for byte in available {
            consumed += 1;
            total += 1;
            if *byte == b'\n' {
                out.push(*byte);
                stream.consume(consumed);
                return Ok(total);
            }
            if total > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "DAP header line too long",
                ));
            }
            out.push(*byte);
        }
        let n = available.len();
        stream.consume(n);
    }
}

pub fn write_dap_frame(stream: &mut impl Write, body: &[u8]) -> io::Result<()> {
    if body.len() > MAX_DAP {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "DAP body too large",
        ));
    }
    write!(stream, "Content-Length: {}\r\n\r\n", body.len())?;
    stream.write_all(body)?;
    stream.flush()
}

/// Reads the whole file up to a bounded size.
pub fn read_bounded_file(path: &std::path::Path, limit: u64) -> io::Result<Vec<u8>> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a file"));
    }
    if metadata.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file too large",
        ));
    }
    let mut file = fs::File::open(path)?;
    let mut data = Vec::with_capacity(metadata.len() as usize);
    file.read_to_end(&mut data)?;
    Ok(data)
}
