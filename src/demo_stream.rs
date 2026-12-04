//! The outer command stream of a demo file, read without trusting it.
//!
//! After a 16-byte header a demo is a sequence of commands, each
//! `varint kind | varint tick | varint size | size bytes`. Nothing guards that
//! framing: no checksum, no sync marker. A file that was cut off, has junk
//! appended or was damaged in the middle therefore has to be recognised from
//! the framing itself, and this module is where that happens. It never reads
//! past the end of the file and never sizes an allocation from a length it has
//! not checked against what is left.

use anyhow::{Context as _, Result, ensure};
use source2_demo::{
    prelude::*,
    proto::{CDemoFileInfo, CDemoFullPacket},
    reader::decompress_snappy,
};
use std::{
    fmt,
    fs::File,
    io::{BufReader, ErrorKind, Read, Seek, SeekFrom},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

pub const HEADER_BYTES: u64 = 16;
const MAGIC: &[u8; 8] = b"PBDEMS2\0";
/// Bit of the command kind that marks a Snappy-compressed payload.
const COMPRESSED: u32 = 64;
/// Three varints of at most five bytes each.
const MAX_ENVELOPE_BYTES: usize = 15;
const MAX_COMMAND_BYTES: u64 = 128 * 1024 * 1024;
/// Consecutive commands are 0–2 ticks apart in real demos. This allows a gap
/// of seventeen minutes at 64 ticks per second, and still rejects all but
/// about one in 250 of the tick values that random bytes produce.
const MAX_TICK_STEP: u32 = 1 << 16;
/// A skipped stretch can be any length, and a full packet is identified by
/// far more than its tick. This only excludes the absurd.
const MAX_TICK_GAP: u32 = 1 << 26;
const SCAN_CHUNK_BYTES: usize = 1024 * 1024;

/// What is wrong with the bytes where a command should start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The file ends inside the three numbers that start a command.
    EndsInHeader,
    /// The command is longer than the rest of the file.
    EndsInPayload {
        needs: u64,
        remain: u64,
    },
    /// Zero bytes where a command should start. They would read as an end
    /// marker at tick 0, which is how a hole in a file passes for its end.
    Zeroes,
    BadNumber,
    BadKind(u32),
    TickBackwards {
        tick: u32,
        after: u32,
    },
    TickJump {
        tick: u32,
        after: u32,
    },
    Oversized(u64),
    Compression(String),
    Read(String),
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EndsInHeader => write!(f, "the file ends inside a command header"),
            Self::EndsInPayload { needs, remain } => write!(
                f,
                "a command needs {needs} bytes but the file has only {remain} left"
            ),
            Self::Zeroes => write!(f, "the file holds only zeroes there"),
            Self::BadNumber => write!(f, "a command header is not a valid number"),
            Self::BadKind(kind) => write!(f, "command type {kind} does not exist"),
            Self::TickBackwards { tick, after } => {
                write!(f, "tick {tick} comes after tick {after}")
            }
            Self::TickJump { tick, after } => write!(f, "tick {after} is followed by tick {tick}"),
            Self::Oversized(size) => write!(f, "a command claims to be {size} bytes long"),
            // The decompressor's own message is kept for `Debug`; it names
            // offsets inside the block, which mean nothing to a reader.
            Self::Compression(_) => write!(f, "a compressed command cannot be unpacked"),
            Self::Read(error) => write!(f, "the file could not be read ({error})"),
        }
    }
}

/// A place in the file where no valid command starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Damage {
    pub offset: u64,
    pub fault: Fault,
    /// The header itself was sound and only the end of the file is missing:
    /// what an interrupted download or recording leaves behind. `false` when
    /// the bytes there are not a command header at all.
    pub cut_short: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Envelope {
    kind: u32,
    tick: u32,
    size: u32,
    /// Bytes the three numbers took.
    len: usize,
}

fn varint(bytes: &[u8], at: &mut usize) -> Result<u32, Fault> {
    let mut value = 0_u32;
    for shift in (0..35).step_by(7) {
        let byte = *bytes.get(*at).ok_or(Fault::EndsInHeader)?;
        *at += 1;
        // The fifth byte holds the top four bits and ends the number.
        if shift == 28 && byte > 15 {
            return Err(Fault::BadNumber);
        }
        value |= u32::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return Ok(value);
        }
    }
    Err(Fault::BadNumber)
}

/// `bytes` is whatever the file has at a command start, up to
/// [`MAX_ENVELOPE_BYTES`]; fewer only at the end of the file.
fn envelope(bytes: &[u8]) -> Result<Envelope, Fault> {
    let mut at = 0;
    let kind = varint(bytes, &mut at)?;
    let tick = varint(bytes, &mut at)?;
    let size = varint(bytes, &mut at)?;
    Ok(Envelope {
        kind,
        tick,
        size,
        len: at,
    })
}

/// One command, its payload decompressed.
pub struct Command {
    /// File offset of the command's first byte, and of the byte after it.
    pub offset: u64,
    pub end: u64,
    /// `None` for a command type this build does not know: extra data that is
    /// framed correctly and can be skipped.
    pub kind: Option<EDemoCommands>,
    pub tick: u32,
    pub payload: Vec<u8>,
}

pub struct DemoStream<R> {
    input: R,
    /// Where `input` stands, when known. Commands are read back to back, so
    /// nearly every seek is a no-op that must not empty a read buffer.
    cursor: Option<u64>,
    len: u64,
    position: u64,
    /// Tick of the last timed command. Sign-on commands carry `u32::MAX`.
    last_tick: Option<u32>,
    info_offset: u64,
}

impl DemoStream<BufReader<File>> {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("Open {}", path.display()))?;
        Self::new(BufReader::with_capacity(1024 * 1024, file))
    }
}

impl<R: Read + Seek> DemoStream<R> {
    /// Fails only for a file that is not a demo at all, or holds no commands.
    pub fn new(mut input: R) -> Result<Self> {
        let len = input.seek(SeekFrom::End(0))?;
        input.seek(SeekFrom::Start(0))?;
        ensure!(len > 0, "The demo file is empty");
        let mut header = [0; HEADER_BYTES as usize];
        let got = read_up_to(&mut input, &mut header)?;
        ensure!(
            got >= MAGIC.len() && header[..MAGIC.len()] == *MAGIC,
            "Not a CS2 / Source 2 demo (Source 1 demos are not supported)"
        );
        ensure!(
            len > HEADER_BYTES,
            "The demo holds only a file header: nothing was recorded or downloaded after it"
        );
        let info_offset = u64::from(u32::from_le_bytes([
            header[8], header[9], header[10], header[11],
        ]));
        Ok(Self {
            input,
            cursor: None,
            len,
            position: HEADER_BYTES,
            last_tick: None,
            info_offset,
        })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len <= HEADER_BYTES
    }

    /// Offset of the next command.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Size the header says the finished file has: the closing metadata block
    /// is the last thing in it. `None` when the recorder never filled it in.
    pub fn declared_len(&self) -> Option<u64> {
        (self.info_offset >= HEADER_BYTES).then_some(self.info_offset)
    }

    /// The closing metadata block, if the header points at one that is there.
    /// Leaves the stream at the first command.
    pub fn file_info(&mut self) -> Option<CDemoFileInfo> {
        let offset = self.declared_len().filter(|offset| *offset < self.len)?;
        let command = self.command_at(offset, None, 0).ok()?;
        if command.kind != Some(EDemoCommands::DemFileInfo) {
            return None;
        }
        CDemoFileInfo::decode(command.payload.as_slice()).ok()
    }

    fn damage(&self, offset: u64, fault: Fault, cut_short: bool) -> Damage {
        Damage {
            offset,
            fault,
            cut_short,
        }
    }

    fn seek_to(&mut self, offset: u64) -> std::io::Result<()> {
        match self.cursor.take() {
            Some(cursor) if cursor == offset => {}
            // Relative, so a buffered reader keeps what it has already read.
            Some(cursor) => self.input.seek_relative(offset as i64 - cursor as i64)?,
            None => {
                self.input.seek(SeekFrom::Start(offset))?;
            }
        }
        self.cursor = Some(offset);
        Ok(())
    }

    /// Reads up to `buffer.len()` bytes at `offset`; fewer only at the end.
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.seek_to(offset)?;
        self.cursor = None;
        let got = read_up_to(&mut self.input, buffer)?;
        self.cursor = Some(offset + got as u64);
        Ok(got)
    }

    /// Whether a command with this header can come `max_step` ticks or fewer
    /// after tick `after`.
    fn plausible(
        &self,
        envelope: &Envelope,
        payload_at: u64,
        after: Option<u32>,
        max_step: u32,
    ) -> Result<(), Fault> {
        // Kinds are below 64, plus the compression bit: one byte.
        if envelope.kind >= 2 * COMPRESSED {
            return Err(Fault::BadKind(envelope.kind));
        }
        if let Some(after) = after
            && envelope.tick != u32::MAX
        {
            if envelope.tick < after {
                return Err(Fault::TickBackwards {
                    tick: envelope.tick,
                    after,
                });
            }
            if envelope.tick - after > max_step {
                return Err(Fault::TickJump {
                    tick: envelope.tick,
                    after,
                });
            }
        }
        let (size, remain) = (
            u64::from(envelope.size),
            self.len.saturating_sub(payload_at),
        );
        if size > remain {
            return Err(Fault::EndsInPayload {
                needs: size,
                remain,
            });
        }
        if size > MAX_COMMAND_BYTES {
            return Err(Fault::Oversized(size));
        }
        Ok(())
    }

    /// Reads the command at `offset` without moving the stream.
    fn command_at(
        &mut self,
        offset: u64,
        after: Option<u32>,
        max_step: u32,
    ) -> Result<Command, Damage> {
        let mut head = [0; MAX_ENVELOPE_BYTES];
        let got = self
            .read_at(offset, &mut head)
            .map_err(|e| self.damage(offset, Fault::Read(e.to_string()), false))?;
        // An end marker is three zero bytes only at tick 0, and then a
        // command or the end of the file follows, never a fourth.
        if got >= 4 && head[..4] == [0; 4] {
            return Err(self.damage(offset, Fault::Zeroes, false));
        }
        let envelope = envelope(&head[..got]).map_err(|fault| {
            // Nothing but the end of the file is wrong with a header that
            // simply stops.
            let cut_short = fault == Fault::EndsInHeader;
            self.damage(offset, fault, cut_short)
        })?;
        let payload_at = offset + envelope.len as u64;
        let plausible = self.plausible(&envelope, payload_at, after, max_step);
        plausible.map_err(|fault| {
            let cut_short = matches!(fault, Fault::EndsInPayload { .. })
                && EDemoCommands::try_from((envelope.kind & !COMPRESSED) as i32).is_ok();
            self.damage(offset, fault, cut_short)
        })?;
        // `plausible` bounded the size by what the file has left.
        let mut payload = vec![0; envelope.size as usize];
        let buffered = (got - envelope.len).min(payload.len());
        payload[..buffered].copy_from_slice(&head[envelope.len..envelope.len + buffered]);
        let rest = self
            .read_at(payload_at + buffered as u64, &mut payload[buffered..])
            .map_err(|e| self.damage(offset, Fault::Read(e.to_string()), false))?;
        if buffered + rest != payload.len() {
            // The file shrank after its length was taken.
            let fault = Fault::EndsInPayload {
                needs: u64::from(envelope.size),
                remain: (buffered + rest) as u64,
            };
            return Err(self.damage(offset, fault, true));
        }
        if envelope.kind & COMPRESSED != 0 {
            payload = decompress_snappy(&payload)
                .map_err(|e| self.damage(offset, Fault::Compression(e.to_string()), false))?;
        }
        Ok(Command {
            offset,
            end: payload_at + u64::from(envelope.size),
            kind: EDemoCommands::try_from((envelope.kind & !COMPRESSED) as i32).ok(),
            tick: envelope.tick,
            payload,
        })
    }

    fn accept(&mut self, command: &Command) {
        self.position = command.end;
        if command.kind == Some(EDemoCommands::DemSyncTick) {
            // The end of a sign-on. A recording that signs on again, after a
            // level change, starts counting from wherever the server is.
            self.last_tick = None;
        } else if command.tick != u32::MAX {
            self.last_tick = Some(command.tick);
        }
    }

    /// The next command, `None` at the end of the file. After `Err` the stream
    /// has not moved: stop, or continue from [`Self::find_full_packet`].
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Command>, Damage> {
        if self.position >= self.len {
            return Ok(None);
        }
        let command = self.command_at(self.position, self.last_tick, MAX_TICK_STEP)?;
        self.accept(&command);
        Ok(Some(command))
    }

    /// Searches from `from` for the next full packet: the periodic snapshot
    /// that carries the complete entity and string-table state, and so the
    /// only place decoding can start again after damage.
    ///
    /// With no sync marker in the format, a full packet is recognised by
    /// everything about it being right at once: its kind, a tick that
    /// continues from the last good one, a size that fits the file, a payload
    /// that unpacks and decodes into both of its parts, and a plausible
    /// command after it. Random bytes do not pass that.
    ///
    /// `after` is the tick of the last command the caller trusts: the stream's
    /// own idea of it may come from the damage. On success the stream
    /// continues after the returned command. `Err` means cancelled.
    pub fn find_full_packet(
        &mut self,
        from: u64,
        after: Option<u32>,
        cancel: &AtomicBool,
    ) -> Result<Option<Command>> {
        let mut chunk = vec![0; SCAN_CHUNK_BYTES];
        let mut base = from.max(HEADER_BYTES);
        while base < self.len {
            ensure!(!cancel.load(Ordering::Relaxed), "Operation cancelled");
            let Ok(got) = self.read_at(base, &mut chunk) else {
                return Ok(None);
            };
            if got == 0 {
                break;
            }
            // Candidates need their whole header in view, so all but the last
            // chunk leave a tail for the next one to pick up.
            let last_chunk = base + got as u64 >= self.len;
            let usable = if last_chunk {
                got
            } else {
                got - MAX_ENVELOPE_BYTES
            };
            for index in 0..usable {
                if chunk[index] & !(COMPRESSED as u8) != EDemoCommands::DemFullPacket as u8 {
                    continue;
                }
                let window = &chunk[index..got.min(index + MAX_ENVELOPE_BYTES)];
                let offset = base + index as u64;
                if let Some(command) = self.full_packet_at(offset, window, after) {
                    self.accept(&command);
                    return Ok(Some(command));
                }
            }
            base += usable as u64;
        }
        Ok(None)
    }

    fn full_packet_at(
        &mut self,
        offset: u64,
        window: &[u8],
        after: Option<u32>,
    ) -> Option<Command> {
        // Cheap checks on bytes already in memory reject nearly every
        // candidate before the file is touched.
        let header = envelope(window).ok()?;
        let payload_at = offset + header.len as u64;
        if header.tick == u32::MAX
            || self
                .plausible(&header, payload_at, after, MAX_TICK_GAP)
                .is_err()
        {
            return None;
        }
        let command = self.command_at(offset, after, MAX_TICK_GAP).ok()?;
        let packet = CDemoFullPacket::decode(command.payload.as_slice()).ok()?;
        if packet.string_table.is_none() || packet.packet.is_none() {
            return None;
        }
        // What follows must look like a command that continues from here,
        // unless the file ends first.
        let mut next = [0; MAX_ENVELOPE_BYTES];
        let got = self.read_at(command.end, &mut next).ok()?;
        let follows = match envelope(&next[..got]) {
            Ok(next) => {
                next.kind < 2 * COMPRESSED
                    && (next.tick == u32::MAX
                        || (next.tick >= command.tick && next.tick - command.tick <= MAX_TICK_STEP))
            }
            Err(fault) => fault == Fault::EndsInHeader,
        };
        follows.then_some(command)
    }
}

fn read_up_to(input: &mut impl Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match input.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use source2_demo::{
        proto::{CDemoPacket, CDemoStringTables},
        writer::{write_demo_message, write_demo_message_with_compression},
    };
    use std::io::Cursor;

    pub(crate) fn header() -> Vec<u8> {
        b"PBDEMS2\0\0\0\0\0\0\0\0\0".to_vec()
    }

    pub(crate) fn push(bytes: &mut Vec<u8>, kind: EDemoCommands, tick: u32, payload: &[u8]) {
        write_demo_message(bytes, kind, tick, payload).expect("command");
    }

    /// A structurally valid full packet with nothing in it.
    pub(crate) fn full_packet(bytes: &mut Vec<u8>, tick: u32, compressed: bool) {
        let packet = CDemoFullPacket {
            string_table: Some(CDemoStringTables::default()),
            packet: Some(CDemoPacket { data: Some(vec![]) }),
        };
        write_demo_message_with_compression(
            bytes,
            EDemoCommands::DemFullPacket,
            tick,
            &packet.encode_to_vec(),
            compressed,
        )
        .expect("full packet");
    }

    fn stream(bytes: Vec<u8>) -> DemoStream<Cursor<Vec<u8>>> {
        DemoStream::new(Cursor::new(bytes)).expect("stream")
    }

    /// Header, sign-on, then one packet per tick with a full packet every 64.
    fn recording(ticks: u32) -> (Vec<u8>, Vec<u64>) {
        let mut bytes = header();
        let mut offsets = vec![];
        push(&mut bytes, EDemoCommands::DemFileHeader, u32::MAX, &[1; 40]);
        push(&mut bytes, EDemoCommands::DemSyncTick, u32::MAX, &[]);
        for tick in 0..ticks {
            if tick % 64 == 0 {
                offsets.push(bytes.len() as u64);
                full_packet(&mut bytes, tick, tick % 128 == 0);
            }
            offsets.push(bytes.len() as u64);
            push(
                &mut bytes,
                EDemoCommands::DemPacket,
                tick,
                &[tick as u8; 300],
            );
        }
        (bytes, offsets)
    }

    fn drain(stream: &mut DemoStream<Cursor<Vec<u8>>>) -> (usize, Option<Damage>) {
        let mut count = 0;
        loop {
            match stream.next() {
                Ok(Some(_)) => count += 1,
                Ok(None) => return (count, None),
                Err(damage) => return (count, Some(damage)),
            }
        }
    }

    #[test]
    fn numbers_are_bounded_to_five_bytes_and_thirty_two_bits() {
        let read = |bytes: &[u8]| varint(bytes, &mut 0);
        assert_eq!(read(&[0]), Ok(0));
        assert_eq!(read(&[0xAC, 0x02]), Ok(300));
        assert_eq!(read(&[0xFF, 0xFF, 0xFF, 0xFF, 0x0F]), Ok(u32::MAX));
        assert_eq!(read(&[0xFF, 0xFF, 0xFF, 0xFF, 0x1F]), Err(Fault::BadNumber));
        assert_eq!(read(&[0xFF; 6]), Err(Fault::BadNumber));
        assert_eq!(read(&[]), Err(Fault::EndsInHeader));
        assert_eq!(read(&[0x80, 0x80]), Err(Fault::EndsInHeader));
        assert_eq!(
            envelope(&[71, 0xAC, 0x02, 5, 9, 9]),
            Ok(Envelope {
                kind: 71,
                tick: 300,
                size: 5,
                len: 4
            })
        );
    }

    #[test]
    fn files_that_are_not_demos_are_refused_with_the_reason() {
        let error = |bytes: &[u8]| {
            DemoStream::new(Cursor::new(bytes.to_vec()))
                .err()
                .expect("refused")
                .to_string()
        };
        assert!(error(b"").contains("empty"));
        assert!(error(b"PBDE").contains("Not a CS2"));
        assert!(error(b"HL2DEMO\0 a Source 1 demo header").contains("Not a CS2"));
        assert!(error(&header()).contains("only a file header"));
    }

    #[test]
    fn an_intact_stream_is_read_to_its_last_byte() {
        let (bytes, offsets) = recording(200);
        let len = bytes.len() as u64;
        let mut stream = stream(bytes);
        assert_eq!(drain(&mut stream), (2 + offsets.len(), None));
        assert_eq!(stream.position(), len);
    }

    #[test]
    fn a_cut_anywhere_yields_every_complete_command_before_it() {
        let (bytes, offsets) = recording(70);
        let sign_on = 2;
        // Every cut position inside the tick commands, boundary or not.
        for cut in offsets[0] as usize..bytes.len() {
            let mut stream = stream(bytes[..cut].to_vec());
            let complete = offsets.iter().filter(|&&o| o < cut as u64).count();
            let on_boundary = offsets.contains(&(cut as u64));
            let (count, damage) = drain(&mut stream);
            if on_boundary {
                assert_eq!((count, damage), (sign_on + complete, None), "cut {cut}");
            } else {
                let damage = damage.unwrap_or_else(|| panic!("cut {cut} went unnoticed"));
                assert_eq!(count, sign_on + complete - 1, "cut {cut}");
                assert_eq!(damage.offset, offsets[complete - 1], "cut {cut}");
                assert!(damage.cut_short, "cut {cut}: {:?}", damage.fault);
            }
        }
    }

    #[test]
    fn a_length_beyond_the_file_is_reported_without_allocating_it() {
        let mut bytes = header();
        push(&mut bytes, EDemoCommands::DemSyncTick, u32::MAX, &[]);
        // DemPacket at tick 0 claiming 4 GiB.
        bytes.extend([7, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F, 1, 2, 3]);
        let mut stream = stream(bytes);
        let (count, damage) = drain(&mut stream);
        assert_eq!(count, 1);
        assert_eq!(
            damage.expect("damage").fault,
            Fault::EndsInPayload {
                needs: u64::from(u32::MAX),
                remain: 3
            }
        );
    }

    #[test]
    fn unknown_command_types_are_skipped_by_their_length() {
        let mut bytes = header();
        push(&mut bytes, EDemoCommands::DemSyncTick, u32::MAX, &[]);
        bytes.extend([40, 5, 3, 0xAA, 0xBB, 0xCC]); // kind 40 does not exist
        push(&mut bytes, EDemoCommands::DemPacket, 6, &[1, 2]);
        let mut stream = stream(bytes);
        assert!(
            stream
                .next()
                .expect("sync")
                .expect("command")
                .kind
                .is_some()
        );
        let unknown = stream.next().expect("unknown").expect("command");
        assert_eq!((unknown.kind, unknown.tick), (None, 5));
        assert_eq!(unknown.payload, [0xAA, 0xBB, 0xCC]);
        let packet = stream.next().expect("packet").expect("command");
        assert_eq!(packet.kind, Some(EDemoCommands::DemPacket));
        assert!(stream.next().expect("end").is_none());
    }

    #[test]
    fn zeroes_and_time_running_backwards_are_not_commands() {
        let (mut bytes, _) = recording(10);
        let intact = bytes.len();
        // Zeroes would parse as "DemStop, tick 0, empty", over and over.
        bytes.extend([0; 64]);
        let mut zeroed = stream(bytes.clone());
        let (_, damage) = drain(&mut zeroed);
        let damage = damage.expect("zero fill noticed");
        assert_eq!(damage.offset, intact as u64);
        assert_eq!(damage.fault, Fault::Zeroes);
        assert!(!damage.cut_short);
        // Also where no tick has been seen yet to compare with.
        let mut early = header();
        push(&mut early, EDemoCommands::DemSyncTick, u32::MAX, &[]);
        early.extend([0; 64]);
        let (count, damage) = drain(&mut stream(early));
        assert_eq!((count, damage.expect("noticed").fault), (1, Fault::Zeroes));
        // A real end marker at tick 0 is followed by a command or by nothing.
        let mut ended = header();
        push(&mut ended, EDemoCommands::DemSyncTick, u32::MAX, &[]);
        push(&mut ended, EDemoCommands::DemStop, 0, &[]);
        assert_eq!(drain(&mut stream(ended.clone())), (2, None));
        push(&mut ended, EDemoCommands::DemFileInfo, 0, &[]);
        assert_eq!(drain(&mut stream(ended)), (3, None));

        bytes.truncate(intact);
        bytes.extend([7, 3, 0]); // a packet at tick 3, after tick 9
        let (_, damage) = drain(&mut stream(bytes.clone()));
        assert_eq!(
            damage.expect("backwards noticed").fault,
            Fault::TickBackwards { tick: 3, after: 9 }
        );

        bytes.truncate(intact);
        bytes.extend([7, 0xFF, 0xFF, 0x7F, 0]); // tick 2 million
        let (_, damage) = drain(&mut stream(bytes.clone()));
        assert!(matches!(
            damage.expect("jump noticed").fault,
            Fault::TickJump { .. }
        ));

        bytes.truncate(intact);
        bytes.extend([0xFF; 32]);
        let (_, damage) = drain(&mut stream(bytes.clone()));
        assert_eq!(damage.expect("0xFF fill noticed").fault, Fault::BadNumber);

        bytes.truncate(intact);
        bytes.extend([200, 1, 9, 0]); // kind 200
        let (_, damage) = drain(&mut stream(bytes));
        assert_eq!(damage.expect("kind noticed").fault, Fault::BadKind(200));
    }

    #[test]
    fn ticks_may_start_over_after_a_second_sign_on() {
        let (mut bytes, _) = recording(10);
        let first = bytes.len();
        push(&mut bytes, EDemoCommands::DemSignonPacket, u32::MAX, &[]);
        push(&mut bytes, EDemoCommands::DemSyncTick, u32::MAX, &[]);
        for tick in 0..5 {
            push(&mut bytes, EDemoCommands::DemPacket, tick, &[9; 30]);
        }
        let (count, damage) = drain(&mut stream(bytes.clone()));
        assert_eq!((count, damage), (2 + 11 + 2 + 5, None));
        // Without a sign-on in between, the same ticks are damage.
        bytes.drain(first..first + 14);
        let (_, damage) = drain(&mut stream(bytes));
        assert_eq!(
            damage.expect("damage").fault,
            Fault::TickBackwards { tick: 0, after: 9 }
        );
    }

    #[test]
    fn a_compressed_command_that_does_not_unpack_is_damage_not_a_crash() {
        let mut bytes = header();
        push(&mut bytes, EDemoCommands::DemSyncTick, u32::MAX, &[]);
        // Compressed DemPacket whose Snappy header promises 4 GiB.
        bytes.extend([7 | 64, 0, 6, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F, 0]);
        let (count, damage) = drain(&mut stream(bytes));
        assert_eq!(count, 1);
        assert!(matches!(
            damage.expect("damage").fault,
            Fault::Compression(_)
        ));
    }

    #[test]
    fn resync_finds_the_next_full_packet_after_overwritten_bytes() {
        let (mut bytes, offsets) = recording(200);
        // Overwrite from inside tick 70's packet across the next headers.
        let start = offsets[75] as usize + 20;
        for (index, byte) in bytes[start..start + 900].iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(151) ^ 0x5A;
        }
        let mut stream = stream(bytes.clone());
        let (_, damage) = drain(&mut stream);
        let damage = damage.expect("damage");
        assert!(damage.offset > start as u64 && damage.offset < start as u64 + 1200);

        let cancel = AtomicBool::new(false);
        let found = stream
            .find_full_packet(damage.offset, Some(73), &cancel)
            .expect("not cancelled")
            .expect("full packet");
        assert_eq!(found.kind, Some(EDemoCommands::DemFullPacket));
        assert_eq!(found.tick, 128);
        // Reading continues normally after it, to the end of the file.
        let (rest, damage) = drain(&mut stream);
        assert_eq!(damage, None);
        assert_eq!(rest, 200 - 128 + 1); // packets 128..200 and the full packet at 192
        assert_eq!(stream.position(), bytes.len() as u64);

        // Nothing to find after the last full packet.
        let last = found.end;
        assert!(
            DemoStream::new(Cursor::new(bytes[..last as usize + 400].to_vec()))
                .expect("stream")
                .find_full_packet(last, Some(128), &cancel)
                .expect("not cancelled")
                .is_none()
        );
    }

    #[test]
    fn resync_refuses_lookalikes() {
        let cancel = AtomicBool::new(false);
        let find = |tail: &[u8], last_tick: u32| {
            let mut bytes = header();
            push(&mut bytes, EDemoCommands::DemSyncTick, u32::MAX, &[]);
            push(&mut bytes, EDemoCommands::DemPacket, last_tick, &[0; 8]);
            let from = bytes.len() as u64;
            bytes.extend(tail);
            let mut stream = stream(bytes);
            while let Ok(Some(_)) = stream.next() {}
            stream
                .find_full_packet(from, Some(last_tick), &cancel)
                .expect("not cancelled")
                .map(|c| c.tick)
        };
        let mut real = vec![];
        full_packet(&mut real, 500, true);
        assert_eq!(find(&real, 400), Some(500));
        // The same bytes cannot continue a recording that is already past them.
        assert_eq!(find(&real, 501), None);
        // A full-packet header on a payload that is not one.
        let mut fake = vec![];
        push(&mut fake, EDemoCommands::DemFullPacket, 500, &[0xEE; 64]);
        assert_eq!(find(&fake, 400), None);
        let mut empty = vec![];
        push(&mut empty, EDemoCommands::DemFullPacket, 500, &[]);
        assert_eq!(find(&empty, 400), None);
        // A real one followed by something that cannot be the next command.
        let mut orphan = real.clone();
        orphan.extend([7, 3, 0]); // tick 3 after tick 500
        assert_eq!(find(&orphan, 400), None);
        // Junk in front of a real one is skipped byte by byte.
        let mut buried = vec![13, 77, 13, 0xFF, 77, 0, 13, 13];
        buried.extend(&real);
        assert_eq!(find(&buried, 400), Some(500));
    }

    #[test]
    fn resync_sees_packets_that_straddle_scan_chunks() {
        let mut bytes = header();
        push(&mut bytes, EDemoCommands::DemSyncTick, u32::MAX, &[]);
        push(&mut bytes, EDemoCommands::DemPacket, 1, &[0; 4]);
        let from = bytes.len() as u64;
        let cancel = AtomicBool::new(false);
        // Put the full packet's header on every position around the boundary.
        for shift in 0..2 * MAX_ENVELOPE_BYTES {
            let mut bytes = bytes.clone();
            let pad = SCAN_CHUNK_BYTES - MAX_ENVELOPE_BYTES - MAX_ENVELOPE_BYTES / 2 + shift;
            bytes.extend(std::iter::repeat_n(0xF7, pad));
            full_packet(&mut bytes, 90, false);
            push(&mut bytes, EDemoCommands::DemPacket, 90, &[0; 4]);
            let mut stream = stream(bytes);
            while let Ok(Some(_)) = stream.next() {}
            let found = stream
                .find_full_packet(from, Some(1), &cancel)
                .expect("not cancelled")
                .unwrap_or_else(|| panic!("shift {shift}"));
            assert_eq!(found.offset, from + pad as u64);
        }
        cancel.store(true, Ordering::Relaxed);
        assert!(
            stream(bytes)
                .find_full_packet(HEADER_BYTES, None, &cancel)
                .is_err()
        );
    }

    #[test]
    fn closing_metadata_is_read_only_where_the_header_points_at_it() {
        let (mut bytes, _) = recording(5);
        push(&mut bytes, EDemoCommands::DemStop, 4, &[]);
        let offset = bytes.len() as u32;
        let info = CDemoFileInfo {
            playback_ticks: Some(4),
            ..Default::default()
        };
        push(
            &mut bytes,
            EDemoCommands::DemFileInfo,
            4,
            &info.encode_to_vec(),
        );
        let total = bytes.len();

        assert!(stream(bytes.clone()).file_info().is_none(), "offset 0");
        bytes[8..12].copy_from_slice(&offset.to_le_bytes());
        let mut complete = stream(bytes.clone());
        assert_eq!(complete.declared_len(), Some(u64::from(offset)));
        assert_eq!(complete.file_info().expect("info").playback_ticks, Some(4));
        // Reading still starts at the first command afterwards.
        assert_eq!(complete.position(), HEADER_BYTES);
        assert_eq!(drain(&mut complete).1, None);

        // A cut file keeps the pointer but has lost what it points at.
        for keep in [total - 30, total - 2] {
            let mut cut = stream(bytes[..keep].to_vec());
            assert!(cut.file_info().is_none(), "{keep} of {total} bytes");
            assert_eq!(cut.declared_len(), Some(u64::from(offset)));
        }
        // Pointing at a command that is not the metadata block is not enough.
        bytes[8..12].copy_from_slice(&(offset - 5).to_le_bytes());
        assert!(stream(bytes).file_info().is_none());
    }
}
