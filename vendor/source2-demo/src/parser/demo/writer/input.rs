use crate::error::ParserError;
use crate::parser::demo::writer::DemoWriter;
use crate::proto::EDemoCommands;
use crate::reader::{BitsReader, MessageReader};
use std::io::{Seek, Write};

pub(crate) struct RawDemoMessage {
    pub(crate) msg_type: EDemoCommands,
    pub(crate) tick: u32,
    pub(crate) raw_payload: Vec<u8>,
    pub(crate) compressed: bool,
    /// Byte offset of this command in the input demo.
    pub(crate) input_offset: u64,
}

/// Length of the canonical varint encoding the demo format uses for `value`.
fn var_u32_len(value: u32) -> u64 {
    u64::from((32 - value.leading_zeros()).max(1).div_ceil(7))
}

impl<'a, R, W> DemoWriter<'a, R, W>
where
    R: BitsReader + MessageReader,
    W: Write + Seek,
{
    pub(crate) fn read_next_raw_message(&mut self) -> Result<Option<RawDemoMessage>, ParserError> {
        self.parser.reader.refill();
        if self.parser.reader.remaining_bytes() == 0 {
            return Ok(None);
        }

        let input_offset = self.input_offset;
        let cmd = self.parser.reader.read_var_u32();
        let tick = self.parser.reader.read_var_u32();
        let size = self.parser.reader.read_var_u32();
        self.input_offset +=
            var_u32_len(cmd) + var_u32_len(tick) + var_u32_len(size) + u64::from(size);
        let cmd = cmd as i32;
        let compressed = cmd & EDemoCommands::DemIsCompressed as i32 != 0;
        let msg_type = EDemoCommands::try_from(cmd & !(EDemoCommands::DemIsCompressed as i32))?;
        let raw_payload = self.parser.reader.read_bytes(size);
        if raw_payload.len() != size as usize {
            return Err(ParserError::Truncated {
                needed: u64::from(size),
                available: raw_payload.len() as u64,
            });
        }

        Ok(Some(RawDemoMessage {
            msg_type,
            tick,
            raw_payload,
            compressed,
            input_offset,
        }))
    }

    pub(crate) fn decode_raw_payload(message: &RawDemoMessage) -> Result<Vec<u8>, ParserError> {
        if message.compressed {
            crate::stream::decompress_snappy(message.raw_payload.as_slice())
        } else {
            Ok(message.raw_payload.clone())
        }
    }

    pub(crate) fn materialize_payload(
        payload: &mut Option<Vec<u8>>,
        message: &RawDemoMessage,
    ) -> Result<Vec<u8>, ParserError> {
        payload
            .take()
            .map(Ok)
            .unwrap_or_else(|| Self::decode_raw_payload(message))
    }
}
