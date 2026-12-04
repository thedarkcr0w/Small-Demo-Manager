//! Damaged input: nothing is read past the end of its data, no allocation is
//! sized by a length that was not checked, and a caller that feeds commands
//! itself can restart from a full packet.

use crate::error::{ParserError, StringTableError};
use crate::parser::{Context, DemoRunner, Interests, Observer, ObserverResult, Parser};
use crate::proto::{
    CDemoFileInfo, CDemoFullPacket, CDemoPacket, CDemoStringTables, CSvcMsgPacketEntities,
    CSvcMsgUpdateStringTable, EDemoCommands, Message, SvcMessages,
};
use crate::reader::{BitsReader, MessageReader, SeekableReader, SliceReader};
use crate::writer::{write_demo_message, BitsWriter, BitstreamWriter};
use crate::StringTable;
use std::cell::RefCell;
use std::io::Cursor;
use std::rc::Rc;

fn replay(messages: &[(EDemoCommands, u32, Vec<u8>)]) -> Vec<u8> {
    let mut replay = b"PBDEMS2\0\0\0\0\0\0\0\0\0".to_vec();
    for (kind, tick, payload) in messages {
        write_demo_message(&mut replay, *kind, *tick, payload).unwrap();
    }
    replay
}

fn packet(messages: &[(i32, Vec<u8>)]) -> Vec<u8> {
    let mut data = Vec::new();
    let mut writer = BitstreamWriter::new(&mut data);
    for (kind, payload) in messages {
        writer.write_ubit_var(*kind as u32).unwrap();
        writer.write_var_u32(payload.len() as u32).unwrap();
        writer.write_bytes(payload).unwrap();
    }
    writer.flush().unwrap();
    drop(writer);
    CDemoPacket { data: Some(data) }.encode_to_vec()
}

fn entities(updated_entries: i32, write: impl FnOnce(&mut BitstreamWriter<'_>)) -> Vec<u8> {
    let mut data = Vec::new();
    let mut writer = BitstreamWriter::new(&mut data);
    write(&mut writer);
    writer.flush().unwrap();
    drop(writer);
    packet(&[(
        SvcMessages::SvcPacketEntities as i32,
        CSvcMsgPacketEntities {
            updated_entries: Some(updated_entries),
            entity_data: Some(data),
            ..Default::default()
        }
        .encode_to_vec(),
    )])
}

/// Records what the parser reports, and asks for entity state so that entity
/// data is decoded at all.
#[derive(Default)]
struct Trace {
    seen: Vec<(u32, EDemoCommands)>,
    ticks_ended: Vec<u32>,
}

impl Observer for Trace {
    fn interests(&self) -> Interests {
        Interests::DEMO_MESSAGE
            | Interests::TICK_END
            | Interests::ENTITY_STATE
            | Interests::STRING_TABLE_STATE
    }

    fn on_demo_command(
        &mut self,
        ctx: &Context,
        kind: EDemoCommands,
        _bytes: &[u8],
    ) -> ObserverResult {
        self.seen.push((ctx.tick(), kind));
        Ok(())
    }

    fn on_tick_end(&mut self, ctx: &Context) -> ObserverResult {
        self.ticks_ended.push(ctx.tick());
        Ok(())
    }
}

fn push_driven() -> (Parser<'static, SliceReader<'static>>, Rc<RefCell<Trace>>) {
    let mut parser = Parser::push_driven(CDemoFileInfo::default());
    let trace = parser.add_observer(Trace::default());
    parser
        .push_command(EDemoCommands::DemSyncTick, u32::MAX, &[])
        .unwrap();
    (parser, trace)
}

#[test]
fn pushed_commands_are_handled_exactly_like_a_stream_that_is_run() {
    let messages = [
        (EDemoCommands::DemFileHeader, u32::MAX, vec![]),
        (EDemoCommands::DemSyncTick, u32::MAX, vec![]),
        (EDemoCommands::DemPacket, 0, packet(&[])),
        (EDemoCommands::DemPacket, 1, packet(&[])),
        (EDemoCommands::DemPacket, 1, packet(&[])),
        (EDemoCommands::DemPacket, 3, packet(&[])),
        (EDemoCommands::DemStop, 3, vec![]),
    ];
    let bytes = replay(&messages);
    let mut run = Parser::from_reader(Cursor::new(bytes)).unwrap();
    let ran = run.add_observer(Trace::default());
    run.run_to_end().unwrap();

    let mut pushed = Parser::push_driven(CDemoFileInfo::default());
    let trace = pushed.add_observer(Trace::default());
    assert!(!pushed.sign_on_complete());
    for (kind, tick, payload) in &messages {
        pushed.push_command(*kind, *tick, payload).unwrap();
    }
    pushed.end_tick().unwrap();
    assert!(pushed.sign_on_complete());

    assert_eq!(trace.borrow().seen, ran.borrow().seen);
    assert_eq!(trace.borrow().ticks_ended, ran.borrow().ticks_ended);
    assert_eq!(trace.borrow().ticks_ended, [0, 1, 3]);
}

#[test]
fn resync_drops_entities_and_takes_the_next_full_packet_in_full() {
    let (mut parser, trace) = push_driven();
    let full = |entity_packet: Vec<u8>| {
        CDemoFullPacket {
            string_table: Some(CDemoStringTables::default()),
            packet: Some(CDemoPacket::decode(entity_packet.as_slice()).unwrap()),
        }
        .encode_to_vec()
    };
    // The first full packet of a stream is applied, later ones are not: they
    // repeat what the deltas in between already said.
    let broken = full(entities(1, |writer| {
        writer.write_ubit_var(0).unwrap();
        writer.write_bits(2, 0).unwrap();
    }));
    parser
        .push_command(EDemoCommands::DemFullPacket, 0, &full(packet(&[])))
        .unwrap();
    parser
        .push_command(EDemoCommands::DemFullPacket, 64, &broken)
        .expect("a later full packet is not decoded");

    // After a resync the next one is, and its content matters again.
    parser.resync();
    assert_eq!(parser.context().tick(), u32::MAX);
    assert_eq!(parser.context().entities().iter().count(), 0);
    let error = parser
        .push_command(EDemoCommands::DemFullPacket, 128, &broken)
        .unwrap_err();
    assert!(matches!(error, ParserError::CorruptData(_)), "{error}");

    parser.resync();
    parser
        .push_command(EDemoCommands::DemFullPacket, 192, &full(packet(&[])))
        .unwrap();
    parser.end_tick().unwrap();
    // The ticks abandoned by the resyncs are never reported as ended.
    assert_eq!(trace.borrow().ticks_ended, [0, 192]);
}

#[test]
fn a_full_packet_without_its_parts_is_an_error_not_a_panic() {
    let (mut parser, _) = push_driven();
    let error = parser
        .push_command(
            EDemoCommands::DemFullPacket,
            0,
            &CDemoFullPacket::default().encode_to_vec(),
        )
        .unwrap_err();
    assert!(matches!(error, ParserError::CorruptData(_)), "{error}");
}

#[test]
fn entity_data_that_does_not_add_up_is_rejected() {
    let corrupt = |payload: Vec<u8>| {
        let (mut parser, _) = push_driven();
        match parser.push_command(EDemoCommands::DemPacket, 1, &payload) {
            Err(ParserError::CorruptData(message)) => message,
            other => panic!("expected corrupt data, got {other:?}"),
        }
    };
    // An update for an entity that was never created.
    let message = corrupt(entities(1, |writer| {
        writer.write_ubit_var(5).unwrap();
        writer.write_bits(2, 0).unwrap();
    }));
    assert!(message.contains("entity 5"), "{message}");
    // An index beyond the entity table.
    let message = corrupt(entities(1, |writer| {
        writer.write_ubit_var(100_000).unwrap();
        writer.write_bits(2, 0).unwrap();
    }));
    assert!(message.contains("out of range"), "{message}");
    // A count far beyond what the data describes.
    let message = corrupt(entities(i32::MAX, |writer| {
        writer.write_bits(8, 0b0100_0000).unwrap(); // entity 0 leaves the view
        writer.write_bytes(&[0; 4]).unwrap();
    }));
    assert!(message.contains("does not exist"), "{message}");
    // Bytes left over after the last entity.
    let message = corrupt(entities(0, |writer| {
        writer.write_bytes(&[0xAB; 3]).unwrap();
    }));
    assert!(message.contains("24 bits were left unread"), "{message}");

    // Padding to the next byte is what a recorder writes.
    let (mut parser, _) = push_driven();
    let padded = entities(1, |writer| {
        writer.write_ubit_var(16).unwrap(); // ten bits
        writer.write_bits(2, 1).unwrap(); // entity 16 leaves the view
    });
    parser
        .push_command(EDemoCommands::DemPacket, 1, &padded)
        .unwrap();
}

#[test]
fn a_string_table_update_for_a_missing_table_is_an_error_not_a_panic() {
    let (mut parser, _) = push_driven();
    let update = CSvcMsgUpdateStringTable {
        table_id: Some(9),
        num_changed_entries: Some(1),
        string_data: Some(vec![0xFF; 4]),
    };
    for table_id in [9, -1] {
        let update = CSvcMsgUpdateStringTable {
            table_id: Some(table_id),
            ..update.clone()
        };
        let payload = packet(&[(
            SvcMessages::SvcUpdateStringTable as i32,
            update.encode_to_vec(),
        )]);
        let error = parser
            .push_command(EDemoCommands::DemPacket, 1, &payload)
            .unwrap_err();
        assert!(
            matches!(
                error,
                ParserError::StringTable(StringTableError::TableNotFoundById(id)) if id == table_id
            ),
            "{error}"
        );
    }
}

#[test]
fn a_string_table_cannot_announce_more_updates_than_its_data_holds() {
    let mut table = StringTable {
        name: "userinfo".into(),
        keys: RefCell::new(vec![String::default(); 32]),
        ..Default::default()
    };
    let mut baselines = Default::default();
    // Zero bits decode as "next index, no key, no value": without a bound a
    // count of two billion appends that many empty rows.
    let error = table
        .parse(&mut baselines, &[0; 8], i32::MAX)
        .err()
        .expect("bounded");
    assert!(
        matches!(error, StringTableError::CorruptEntry(..)),
        "{error}"
    );
    assert!(table.parse(&mut baselines, &[0; 8], -1).is_err());
    assert!(table.items.is_empty());
    // Zero bits are eleven per update here, so five fit in eight bytes.
    assert_eq!(table.parse(&mut baselines, &[0; 8], 5).unwrap().len(), 5);
}

#[test]
fn slice_reads_never_allocate_past_the_data() {
    let data = [1_u8, 2, 3, 4];
    let mut reader = SliceReader::new(&data);
    assert_eq!(reader.read_bytes(u32::MAX), Vec::<u8>::new());
    assert_eq!(reader.read_bits_as_bytes(u32::MAX), Vec::<u8>::new());
    assert_eq!(
        reader.bits_left(),
        Some(32),
        "a refused read consumes nothing"
    );
    assert_eq!(reader.read_bytes(3), [1, 2, 3]);
    assert_eq!(reader.bits_left(), Some(8));
    assert_eq!(reader.read_bits(8), 4);
    assert_eq!(reader.bits_left(), Some(0));
}

#[test]
fn a_command_longer_than_the_stream_is_truncated_not_padded() {
    // DemPacket announcing 4 GiB, with five bytes after it.
    let mut bytes = b"PBDEMS2\0\0\0\0\0\0\0\0\0".to_vec();
    bytes.extend([7, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F, 1, 2, 3, 4, 5]);

    let mut seekable = SeekableReader::new(Cursor::new(bytes.clone())).unwrap();
    seekable.seek(16);
    assert!(matches!(
        seekable.read_next_message(),
        Err(ParserError::Truncated {
            needed: 0xFFFF_FFFF,
            available: 5
        })
    ));
    // The primitive itself returns what is there, never a zero-filled buffer.
    seekable.seek(23);
    assert_eq!(seekable.read_bytes(u32::MAX), [1, 2, 3, 4, 5]);

    let mut slice = SliceReader::new(&bytes[16..]);
    assert!(matches!(
        slice.read_next_message(),
        Err(ParserError::Truncated { available: 5, .. })
    ));

    // The same through the parser: an error, where it used to decode zeroes.
    let mut parser = Parser::from_reader(Cursor::new(bytes)).unwrap();
    assert!(matches!(
        parser.run_to_end(),
        Err(ParserError::Truncated { .. })
    ));
}

#[test]
fn a_compressed_command_cannot_declare_more_than_it_could_hold() {
    // Compressed DemPacket whose Snappy header announces 4 GiB.
    let mut bytes = b"PBDEMS2\0\0\0\0\0\0\0\0\0".to_vec();
    bytes.extend([7 | 64, 0, 6, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F, 0]);
    let mut reader = SeekableReader::new(Cursor::new(bytes)).unwrap();
    reader.seek(16);
    assert!(matches!(
        reader.read_next_message(),
        Err(ParserError::CorruptData(_))
    ));
}

#[test]
fn a_file_info_offset_past_the_end_is_an_error_not_a_panic() {
    let mut bytes = replay(&[(EDemoCommands::DemSyncTick, 0, vec![])]);
    bytes[8..12].copy_from_slice(&1_000_000_u32.to_le_bytes());
    assert!(Parser::from_reader(Cursor::new(bytes.clone())).is_err());
    assert!(Parser::from_slice(&bytes).is_err());
    // Pointing at the very end: there is no command to read.
    let end = bytes.len() as u32;
    bytes[8..12].copy_from_slice(&end.to_le_bytes());
    assert!(Parser::from_slice(&bytes).is_err());
}
