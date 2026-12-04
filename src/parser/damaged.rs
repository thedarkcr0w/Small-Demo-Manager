//! Damaged, unfinished and padded demos: what is still read and how it is
//! reported. The synthetic streams here carry no entities, so they exercise
//! the reading and bookkeeping; the ignored tests at the end run the same
//! damage against a real match.

use super::*;
use crate::demo_stream::{
    DemoStream,
    tests::{full_packet, header, push},
};
use source2_demo::{
    proto::{
        CDemoFileInfo, CDemoPacket, CDemoSendTables, CMsgVoiceAudio, CSvcMsgFlattenedSerializer,
        ProtoFlattenedSerializerT,
    },
    writer::{BitsWriter, BitstreamWriter},
};
use std::path::PathBuf;

fn run(path: &Path, audio: Option<AudioWriter>) -> Result<Parsed> {
    parse(
        path,
        Arc::new(AtomicBool::new(false)),
        Arc::new(|_| {}),
        audio,
    )
}

/// The pass over the file without the "does it name a player" rule, which no
/// synthetic stream can satisfy.
fn decode_file(path: &Path, audio: Option<AudioWriter>) -> Decoded {
    decode(
        path,
        Arc::new(AtomicBool::new(false)),
        Arc::new(|_| {}),
        audio,
    )
    .expect("decode")
}

fn decoded(bytes: &[u8]) -> MatchData {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("demo.dem");
    std::fs::write(&path, bytes).expect("write");
    decode_file(&path, None).game
}

/// A `CDemoPacket` holding the given messages.
fn packet(messages: &[(i32, Vec<u8>)]) -> Vec<u8> {
    let mut data = Vec::new();
    let mut writer = BitstreamWriter::new(&mut data);
    for (kind, payload) in messages {
        writer.write_ubit_var(*kind as u32).expect("kind");
        writer.write_var_u32(payload.len() as u32).expect("size");
        writer.write_bytes(payload).expect("payload");
    }
    writer.flush().expect("flush");
    drop(writer);
    CDemoPacket { data: Some(data) }.encode_to_vec()
}

struct Recording {
    bytes: Vec<u8>,
    /// Offset of the packet recorded for each tick.
    ticks: Vec<usize>,
    /// Offset of the end marker.
    stop: usize,
}

impl Recording {
    /// Inserts a command in front of the packet of `tick`.
    fn insert(&mut self, tick: usize, kind: EDemoCommands, payload: &[u8]) {
        let mut command = vec![];
        push(&mut command, kind, tick as u32, payload);
        let (at, added) = (self.ticks[tick], command.len());
        self.bytes.splice(at..at, command);
        for later in &mut self.ticks[tick..] {
            *later += added;
        }
        self.stop += added;
        let info =
            u32::from_le_bytes([self.bytes[8], self.bytes[9], self.bytes[10], self.bytes[11]]);
        self.bytes[8..12].copy_from_slice(&(info + added as u32).to_le_bytes());
    }
}

/// Sign-on, one empty packet per tick with a full packet every 64 ticks, the
/// end marker and the closing metadata, with the header pointing at it.
fn recording(ticks: u32) -> Recording {
    let mut bytes = header();
    let file_header = CDemoFileHeader {
        map_name: Some("de_damage_test".into()),
        ..Default::default()
    };
    push(
        &mut bytes,
        EDemoCommands::DemFileHeader,
        u32::MAX,
        &file_header.encode_to_vec(),
    );
    let server = CSvcMsgServerInfo {
        tick_interval: Some(1.0 / 64.0),
        ..Default::default()
    };
    push(
        &mut bytes,
        EDemoCommands::DemSignonPacket,
        u32::MAX,
        &packet(&[(SvcMessages::SvcServerInfo as i32, server.encode_to_vec())]),
    );
    push(&mut bytes, EDemoCommands::DemSyncTick, u32::MAX, &[]);
    let mut offsets = vec![];
    for tick in 0..ticks {
        if tick % 64 == 0 {
            full_packet(&mut bytes, tick, true);
        }
        offsets.push(bytes.len());
        push(&mut bytes, EDemoCommands::DemPacket, tick, &packet(&[]));
    }
    let stop = bytes.len();
    push(&mut bytes, EDemoCommands::DemStop, ticks - 1, &[]);
    let info_offset = bytes.len() as u32;
    let info = CDemoFileInfo {
        playback_ticks: Some(ticks as i32 - 1),
        playback_time: Some((ticks - 1) as f32 / 64.0),
        ..Default::default()
    };
    push(
        &mut bytes,
        EDemoCommands::DemFileInfo,
        ticks - 1,
        &info.encode_to_vec(),
    );
    bytes[8..12].copy_from_slice(&info_offset.to_le_bytes());
    Recording {
        bytes,
        ticks: offsets,
        stop,
    }
}

/// The same bytes on every run, and nothing like a demo.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

#[test]
fn an_intact_recording_is_complete_and_says_nothing() {
    let game = decoded(&recording(200).bytes);
    assert_eq!(game.partial, None);
    assert_eq!(game.ticks, 199);
    assert_eq!(game.map, "de_damage_test");
    assert!(game.warnings.iter().all(|w| !w.contains("part of")));
}

#[test]
fn junk_after_the_end_is_ignored_and_the_match_is_complete() {
    let intact = decoded(&recording(200).bytes);
    for junk in [
        noise(4096),
        vec![0; 4096],
        vec![0xFF; 100],
        b"\r\n".to_vec(),
    ] {
        let mut bytes = recording(200).bytes;
        bytes.extend(&junk);
        let game = decoded(&bytes);
        assert_eq!(game.partial, None);
        assert_eq!(game.ticks, intact.ticks);
        assert_eq!(game.duration, intact.duration);
        assert!(
            game.warnings.contains(&format!(
                "Ignored {} bytes after the end of the recording that are not demo data",
                junk.len()
            )),
            "{:?}",
            game.warnings
        );
    }
}

#[test]
fn unknown_commands_are_skipped_without_losing_anything() {
    let mut recording = recording(200);
    // Two commands of a type that does not exist, one of them "compressed".
    let at = recording.ticks[101];
    recording
        .bytes
        .splice(at..at, [40, 100, 3, 1, 2, 3, 41 | 64, 100, 1, 0]);
    let moved = u32::from_le_bytes(recording.bytes[8..12].try_into().expect("offset")) + 10;
    recording.bytes[8..12].copy_from_slice(&moved.to_le_bytes());
    let game = decoded(&recording.bytes);
    assert_eq!(game.partial, None);
    assert_eq!(game.ticks, 199);
    assert!(
        game.warnings
            .contains(&"Skipped 2 demo commands of a type this version does not know".into()),
        "{:?}",
        game.warnings
    );
}

#[test]
fn a_cut_off_file_is_read_up_to_its_last_whole_command() {
    let recording = recording(200);
    let total = recording.bytes.len();
    // Mid-payload, mid-header, and exactly between two commands.
    for (cut, last_tick, why) in [
        (recording.ticks[150] + 4, 149, "cut off"),
        (recording.ticks[150] + 1, 149, "cut off"),
        (recording.ticks[150], 149, "no end marker"),
        (recording.stop, 199, "no end marker"),
    ] {
        let game = decoded(&recording.bytes[..cut]);
        let partial = game
            .partial
            .unwrap_or_else(|| panic!("cut at {cut} unnoticed"));
        assert_eq!(partial.kind, PartialKind::Truncated, "cut at {cut}");
        assert!(partial.reason.contains(why), "{}", partial.reason);
        assert_eq!((partial.last_tick, game.ticks), (last_tick, last_tick));
        assert!(!partial.reached_end);
        assert_eq!(partial.skipped_sections, 0);
        // The header still says how long the file should have been.
        let expected = cut as f32 / total as f32;
        assert!(
            (partial.file_fraction - expected).abs() < 0.02,
            "{} vs {expected}",
            partial.file_fraction
        );
        // The metadata that held the tick count went with the end.
        assert_eq!(partial.recording_fraction, None);
        assert_eq!(game.duration, Some(f64::from(last_tick) / 64.0));
        assert!(
            game.warnings[0].starts_with("Only part of this demo could be read."),
            "{:?}",
            game.warnings
        );
    }
}

#[test]
fn a_damaged_demo_that_names_nobody_fails_with_the_reason() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("cut.dem");
    let recording = recording(200);
    std::fs::write(&path, &recording.bytes[..recording.ticks[150] + 4]).expect("write");
    let error = format!("{:#}", run(&path, None).err().expect("nothing usable"));
    assert!(
        error.starts_with("Nothing usable could be read from this demo. The file is cut off"),
        "{error}"
    );
    // The same stream, complete, is a valid if empty match.
    std::fs::write(&path, &recording.bytes).expect("write");
    assert!(run(&path, None).expect("complete").game.partial.is_none());
}

#[test]
fn an_undecodable_command_is_skipped_to_the_next_full_packet() {
    let recording = recording(200);
    let mut bytes = recording.bytes.clone();
    // Tick 70's packet keeps its header and size but stops being a protobuf.
    let payload = recording.ticks[70] + 3;
    bytes[payload..recording.ticks[71]].fill(0xFF);
    let game = decoded(&bytes);
    let partial = game.partial.expect("partial");
    assert_eq!(partial.kind, PartialKind::Corrupted);
    assert!(
        partial.reason.contains("could not be decoded") && partial.reason.contains("tick 69"),
        "{}",
        partial.reason
    );
    assert_eq!(
        (partial.skipped_sections, partial.skipped_ticks),
        (1, 128 - 69)
    );
    assert!(partial.reached_end);
    assert_eq!((partial.last_tick, game.ticks), (199, 199));
    assert_eq!(
        partial.recording_fraction,
        Some((199.0 - 59.0) / 199.0),
        "ticks that were skipped do not count as read"
    );
    assert!(partial.file_fraction > 0.6 && partial.file_fraction < 0.8);
}

#[test]
fn overwritten_and_zeroed_stretches_are_skipped_wherever_they_fall() {
    let recording = recording(400);
    for (name, fill) in [
        ("noise", None),
        ("zeroes", Some(0_u8)),
        ("0xFF", Some(0xFF)),
    ] {
        let mut bytes = recording.bytes.clone();
        // Two stretches, each starting inside a packet and running over the
        // headers after it; the second also takes out the full packet at 192.
        for (from, to) in [
            (recording.ticks[30] + 2, recording.ticks[33] + 1),
            (recording.ticks[180] + 1, recording.ticks[200]),
        ] {
            let patch = fill.map_or_else(|| noise(to - from), |byte| vec![byte; to - from]);
            bytes[from..to].copy_from_slice(&patch);
        }
        let game = decoded(&bytes);
        let partial = game.partial.unwrap_or_else(|| panic!("{name} unnoticed"));
        assert_eq!(partial.kind, PartialKind::Corrupted, "{name}");
        assert_eq!(partial.skipped_sections, 2, "{name}: {}", partial.reason);
        assert!(partial.reached_end, "{name}");
        assert_eq!(game.ticks, 399, "{name}");
        // Resumed at ticks 64 and 256. The packets the stretches start in may
        // or may not still decode, which is one tick each.
        let lost = partial.skipped_ticks;
        assert!((110..=112).contains(&lost), "{name}: {lost}");
    }
}

#[test]
fn a_hole_of_zeroes_is_not_mistaken_for_the_end_of_the_recording() {
    let recording = recording(400);
    // Zero bytes read as an end marker at tick 0. Right after sign-on there
    // is no earlier tick to contradict that.
    for (from, to, resumed_at) in [
        (recording.ticks[0], recording.ticks[40], 64),
        (recording.ticks[100], recording.ticks[300], 320),
        (recording.ticks[100] + 2, recording.ticks[300] + 2, 320),
    ] {
        let mut bytes = recording.bytes.clone();
        bytes[from..to].fill(0);
        let game = decoded(&bytes);
        let partial = game
            .partial
            .unwrap_or_else(|| panic!("hole at {from} unnoticed"));
        assert_eq!(partial.kind, PartialKind::Corrupted);
        assert_eq!(partial.skipped_sections, 1, "{}", partial.reason);
        assert!(partial.reached_end);
        assert_eq!(game.ticks, 399);
        assert!(
            partial.skipped_ticks <= resumed_at && partial.skipped_ticks + 100 >= resumed_at,
            "{}",
            partial.reason
        );
        assert!(game.warnings.iter().all(|w| !w.contains("Ignored")));
    }
    // Zeroes to the very end: the rest never arrived.
    let mut bytes = recording.bytes.clone();
    bytes[recording.ticks[100]..].fill(0);
    let partial = decoded(&bytes).partial.expect("partial");
    assert_eq!(partial.kind, PartialKind::Corrupted);
    assert!(
        partial.reason.contains("only zeroes") && !partial.reached_end,
        "{}",
        partial.reason
    );
    assert_eq!(partial.last_tick, 99);
}

#[test]
fn an_end_marker_with_more_recording_after_it_is_not_the_end() {
    let mut recording = recording(400);
    // A stray end marker and some noise in the middle of the match.
    let mut stray = vec![];
    push(&mut stray, EDemoCommands::DemStop, 100, &[]);
    stray.extend(noise(50));
    let at = recording.ticks[101];
    recording.bytes.splice(at..at, stray);
    let moved = u32::from_le_bytes(recording.bytes[8..12].try_into().expect("offset")) + 53;
    recording.bytes[8..12].copy_from_slice(&moved.to_le_bytes());
    let game = decoded(&recording.bytes);
    let partial = game.partial.expect("partial");
    assert_eq!(partial.kind, PartialKind::Corrupted);
    assert_eq!(
        (partial.skipped_sections, partial.skipped_ticks),
        (1, 128 - 100)
    );
    assert!(partial.reached_end);
    assert_eq!(game.ticks, 399);
}

#[test]
fn damage_after_the_last_full_packet_ends_the_read_there() {
    let recording = recording(200);
    let mut bytes = recording.bytes.clone();
    let from = recording.ticks[195];
    bytes[from..from + 12].copy_from_slice(&noise(12));
    let game = decoded(&bytes);
    let partial = game.partial.expect("partial");
    assert_eq!(partial.kind, PartialKind::Corrupted);
    assert!(
        partial
            .reason
            .ends_with("Nothing after that could be read."),
        "{}",
        partial.reason
    );
    assert_eq!((partial.last_tick, game.ticks), (194, 194));
    assert_eq!(partial.skipped_sections, 0);
    assert!(!partial.reached_end);
    // The closing metadata is still where the header points.
    assert_eq!(partial.recording_fraction, Some(194.0 / 199.0));
}

/// Send tables whose serializer refers to a field that does not exist: the
/// vendored decoder indexes straight into the missing entry.
fn panicking_send_tables() -> Vec<u8> {
    let serializer = CSvcMsgFlattenedSerializer {
        serializers: vec![ProtoFlattenedSerializerT {
            fields_index: vec![7],
            ..Default::default()
        }],
        ..Default::default()
    }
    .encode_to_vec();
    let mut data = vec![serializer.len() as u8];
    data.extend(serializer);
    CDemoSendTables { data: Some(data) }.encode_to_vec()
}

#[test]
fn a_decoder_panic_costs_one_stretch_of_the_demo_not_the_thread() {
    let mut recording = recording(200);
    recording.insert(100, EDemoCommands::DemSendTables, &panicking_send_tables());
    let game = decoded(&recording.bytes);
    let partial = game.partial.expect("partial");
    assert_eq!(partial.kind, PartialKind::DecoderPanic);
    assert!(
        partial
            .reason
            .starts_with("The decoder crashed on the command at byte"),
        "{}",
        partial.reason
    );
    assert_eq!(
        (partial.skipped_sections, partial.skipped_ticks),
        (1, 128 - 99)
    );
    assert!(partial.reached_end);
    assert_eq!(game.ticks, 199);
}

#[test]
fn damage_during_sign_on_cannot_be_skipped() {
    // Before the sync tick nothing can be decoded, full packets or not.
    let mut bytes = header();
    push(
        &mut bytes,
        EDemoCommands::DemSendTables,
        u32::MAX,
        &panicking_send_tables(),
    );
    bytes.extend(&recording(200).bytes[16..]);
    let game = decoded(&bytes);
    let partial = game.partial.expect("partial");
    assert_eq!(partial.kind, PartialKind::DecoderPanic);
    assert_eq!((partial.skipped_sections, game.ticks), (0, 0));
    assert!(partial.file_fraction < 0.05);
    assert!(game.map.is_empty());
}

#[test]
fn another_games_demo_is_refused_however_much_of_it_is_readable() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("dota.dem");
    let mut bytes = header();
    let file_header = CDemoFileHeader {
        game: Some("dota".into()),
        ..Default::default()
    };
    push(
        &mut bytes,
        EDemoCommands::DemFileHeader,
        u32::MAX,
        &file_header.encode_to_vec(),
    );
    bytes.extend(&recording(100).bytes[16..]);
    std::fs::write(&path, bytes).expect("write");
    let error = run(&path, None).err().expect("refused").to_string();
    assert_eq!(error, "This demo records dota, not Counter-Strike 2");
}

#[test]
fn no_round_is_made_up_from_a_score_that_changed_while_unseen() {
    let mut observer = MatchObserver {
        live: true,
        current_round_start: 10,
        ..Default::default()
    };
    observer.record_scores([0, 0], 10);
    observer.record_scores([1, 0], 100);
    // The next snapshot comes after a skipped stretch and shows 2:0. One
    // round was won in between, but when it ended was not seen.
    observer.lose_continuity();
    observer.record_scores([2, 0], 900);
    assert_eq!(observer.game.rounds.len(), 1);
    assert_eq!(observer.game.completed_rounds, Some(2));
    // Rounds seen from then on are recorded as before.
    observer.record_scores([2, 1], 1500);
    assert_eq!(observer.game.rounds.len(), 2);
    assert_eq!(observer.game.rounds[1].number, 3);
    assert_eq!(observer.game.rounds[1].winner, Some(1));
}

fn opus_frame() -> Vec<u8> {
    let mut encoder =
        opus::Encoder::new(48000, opus::Channels::Mono, opus::Application::Voip).expect("encoder");
    let input: Vec<i16> = (0..960)
        .map(|i| ((i as f32 * 0.05).sin() * 10000.0) as i16)
        .collect();
    let mut encoded = [0; 4000];
    let len = encoder.encode(&input, &mut encoded).expect("encode");
    encoded[..len].to_vec()
}

/// `recording(200)` with one voice packet at each of `at`, taken in turn from
/// `frames`.
fn talking(at: &[usize], frames: &[Vec<u8>]) -> Recording {
    let mut recording = recording(200);
    for (index, &tick) in at.iter().enumerate() {
        let message = CSvcMsgVoiceData {
            xuid: Some(76_561_198_000_000_001),
            audio: Some(CMsgVoiceAudio {
                format: Some(2),
                voice_data: Some(frames[index % frames.len()].clone()),
                section_number: Some(index as u32),
                ..Default::default()
            }),
            ..Default::default()
        };
        recording.insert(
            tick,
            EDemoCommands::DemPacket,
            &packet(&[(SvcMessages::SvcVoiceData as i32, message.encode_to_vec())]),
        );
    }
    recording
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut found = vec![];
    let mut pending = vec![dir.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.path().is_dir() {
                pending.push(entry.path());
            } else {
                found.push(entry.path());
            }
        }
    }
    found
}

#[test]
fn a_bad_voice_packet_is_left_out_and_the_rest_is_extracted() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("voice.dem");
    // Sixteen frames in a row, the tenth of them not Opus.
    let mut frames = vec![opus_frame(); 16];
    frames[9] = vec![0xFF; 3];
    let ticks: Vec<usize> = (40..56).collect();
    std::fs::write(&path, talking(&ticks, &frames).bytes).expect("write");
    let output = dir.path().join("audio");
    let writer = AudioWriter::new(&output, None).expect("writer");
    let parsed = run(&path, Some(writer)).expect("extraction");
    assert_eq!(parsed.game.partial, None);
    let segments: Vec<_> = parsed
        .clips
        .iter()
        .filter(|clip| clip.kind == ClipKind::Segment)
        .collect();
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].duration, 15.0 * 0.02);
    assert!(
        parsed.game.warnings.iter().any(|w| w
            .starts_with("1 voice packets could not be decoded and were left out. First problem:")),
        "{:?}",
        parsed.game.warnings
    );
    assert!(output.join("clips.json").is_file());
    for clip in &parsed.clips {
        let wav = hound::WavReader::open(&clip.path).expect("wav");
        assert!(wav.duration() > 0);
    }
}

#[test]
fn voice_before_the_damage_is_kept_with_its_combined_tracks() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("voice.dem");
    let ticks: Vec<usize> = (20..30).chain(150..160).collect();
    let recording = talking(&ticks, &[opus_frame()]);
    // Cut between the two bursts of speech.
    std::fs::write(&path, &recording.bytes[..recording.ticks[100] + 2]).expect("write");
    let output = dir.path().join("audio");
    let decoded = decode_file(
        &path,
        Some(AudioWriter::new(&output, None).expect("writer")),
    );
    assert_eq!(
        decoded.game.partial.as_ref().map(|p| p.kind),
        Some(PartialKind::Truncated)
    );
    let clips = decoded
        .audio
        .expect("writer")
        .finish(&decoded.game.players)
        .expect("finish");
    let kinds: Vec<_> = clips.iter().map(|clip| clip.kind).collect();
    assert_eq!(
        kinds,
        [ClipKind::Segment, ClipKind::Everyone, ClipKind::PlayerTrack]
    );
    for clip in &clips {
        let wav = hound::WavReader::open(&clip.path).expect("complete wav");
        assert_eq!(wav.duration(), 9600, "ten frames: only the first burst");
    }
    assert_eq!(files_in(&output).len(), 4, "three WAVs and the manifest");
}

#[test]
fn an_extraction_that_fails_leaves_no_audio_behind() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("voice.dem");
    let ticks: Vec<usize> = (20..30).chain(150..160).collect();
    let recording = talking(&ticks, &[opus_frame()]);

    // Damaged, with nobody named: the parse fails after a clip was written.
    std::fs::write(&path, &recording.bytes[..recording.ticks[100] + 2]).expect("write");
    let output = dir.path().join("damaged");
    let writer = AudioWriter::new(&output, None).expect("writer");
    assert!(run(&path, Some(writer)).is_err());
    assert!(!output.exists(), "the directory it created is gone too");

    // Cancelled while the tracks are mixed, with every clip already on disk.
    std::fs::write(&path, &recording.bytes).expect("write");
    let output = dir.path().join("cancelled");
    let decoded = decode_file(
        &path,
        Some(AudioWriter::new(&output, None).expect("writer")),
    );
    let writer = decoded.audio.expect("writer");
    assert!(!writer.is_empty());
    let cancel = AtomicBool::new(true);
    assert!(writer.finish_cancellable(&[], &cancel).is_err());
    assert!(!output.exists());

    // Nothing but undecodable voice is a failed extraction, as before.
    std::fs::write(&path, talking(&ticks, &[vec![0xFF; 3]]).bytes).expect("write");
    let output = dir.path().join("undecodable");
    let writer = AudioWriter::new(&output, None).expect("writer");
    let error = format!("{:#}", run(&path, Some(writer)).err().expect("no voice"));
    assert!(error.contains("Invalid Opus voice packet"), "{error}");
    assert!(!output.exists());

    // A directory that already existed, and what is in it, is not touched.
    let output = dir.path().join("kept");
    std::fs::create_dir(&output).expect("dir");
    std::fs::write(output.join("notes.txt"), b"mine").expect("write");
    let writer = AudioWriter::new(&output, None).expect("writer");
    assert!(run(&path, Some(writer)).is_err());
    assert_eq!(files_in(&output), [output.join("notes.txt")]);
}

/// The same damage on a real match. `SDM_DAMAGED_DEMO` names an intact CS2
/// demo, which is only ever read; the damaged copies go to a temporary
/// directory, or to `SDM_DAMAGED_OUT` to keep them.
mod real {
    use super::*;

    const IGNORED: &str = "Set SDM_DAMAGED_DEMO to a real, intact CS2 demo";

    struct Lab {
        _temp: Option<tempfile::TempDir>,
        source: PathBuf,
        dir: PathBuf,
        bytes: Vec<u8>,
        intact: MatchData,
    }

    impl Lab {
        fn new() -> Self {
            let source = PathBuf::from(std::env::var_os("SDM_DAMAGED_DEMO").expect(IGNORED));
            let before = files::hash_file(&source).expect("hash");
            let (temp, dir) = match std::env::var_os("SDM_DAMAGED_OUT") {
                Some(dir) => {
                    std::fs::create_dir_all(&dir).expect("output directory");
                    (None, PathBuf::from(dir))
                }
                None => {
                    let temp = tempfile::tempdir().expect("dir");
                    let dir = temp.path().to_owned();
                    (Some(temp), dir)
                }
            };
            assert_ne!(
                source.parent().map(files::path_key),
                Some(files::path_key(&dir)),
                "damaged copies must not be written next to the source"
            );
            let intact = run(&source, None).expect("intact demo").game;
            assert_eq!(intact.partial, None, "the source demo must be intact");
            assert!(!intact.players.is_empty() && !intact.rounds.is_empty());
            assert_eq!(files::hash_file(&source).expect("hash"), before);
            Self {
                _temp: temp,
                bytes: std::fs::read(&source).expect("read"),
                source,
                dir,
                intact,
            }
        }

        fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.dir.join(format!("{name}.dem"));
            std::fs::write(&path, bytes).expect("write");
            path
        }

        fn parse(&self, name: &str, bytes: &[u8]) -> MatchData {
            let path = self.write(name, bytes);
            let game = run(&path, None)
                .unwrap_or_else(|e| panic!("{name}: {e:#}"))
                .game;
            eprintln!(
                "{name}: players={} ticks={} rounds={} score={:?}:{:?} partial={}",
                game.players.len(),
                game.ticks,
                game.rounds.len(),
                game.teams[0].score,
                game.teams[1].score,
                game.partial
                    .as_ref()
                    .map_or("none".into(), |p| format!("{p:?}"))
            );
            self.nothing_invented(name, &game);
            game
        }

        /// Whatever a damaged copy reports must have happened in the match.
        fn nothing_invented(&self, name: &str, game: &MatchData) {
            assert!(game.ticks <= self.intact.ticks, "{name}: ticks");
            assert!(game.completed_rounds <= self.intact.completed_rounds);
            for player in &game.players {
                let known = self
                    .intact
                    .players
                    .iter()
                    .find(|p| p.steam_id == player.steam_id && p.name == player.name)
                    .unwrap_or_else(|| panic!("{name}: unknown player {}", player.name));
                // Match statistics only grow, so none may exceed the final one.
                for (seen, last) in [
                    (player.kills, known.kills),
                    (player.deaths, known.deaths),
                    (player.assists, known.assists),
                    (player.damage, known.damage),
                ] {
                    assert!(seen <= last, "{name}: {} {seen:?} > {last:?}", player.name);
                }
            }
            for round in &game.rounds {
                let real = self
                    .intact
                    .rounds
                    .iter()
                    .find(|r| r.number == round.number)
                    .unwrap_or_else(|| panic!("{name}: round {} never happened", round.number));
                assert_eq!(
                    (round.winner, round.end_tick),
                    (real.winner, real.end_tick),
                    "{name}: round {}",
                    round.number
                );
                assert!(round.start_tick >= real.start_tick, "{name}: round start");
            }
            for (seen, last) in game.teams.iter().zip(&self.intact.teams) {
                assert!(seen.score <= last.score, "{name}: team score");
            }
        }

        /// The match itself, without the notes about how it was read.
        fn same_match(&self, name: &str, game: &MatchData) {
            let strip = |game: &MatchData| {
                let mut game = game.clone();
                game.warnings.clear();
                game.partial = None;
                serde_json::to_string(&game).expect("json")
            };
            assert_eq!(strip(game), strip(&self.intact), "{name}");
        }

        fn at(&self, share: f64) -> usize {
            (self.bytes.len() as f64 * share) as usize
        }

        fn patched(&self, patches: &[(f64, Vec<u8>)]) -> Vec<u8> {
            let mut bytes = self.bytes.clone();
            for (share, patch) in patches {
                let at = self.at(*share);
                bytes[at..at + patch.len()].copy_from_slice(patch);
            }
            bytes
        }

        fn end_marker(&self) -> usize {
            let mut stream = DemoStream::open(&self.source).expect("stream");
            loop {
                let command = stream.next().expect("intact").expect("end marker");
                if command.kind == Some(EDemoCommands::DemStop) {
                    return command.offset as usize;
                }
            }
        }
    }

    #[test]
    #[ignore = "Set SDM_DAMAGED_DEMO to a real, intact CS2 demo"]
    fn a_cut_off_real_demo_yields_the_match_up_to_the_cut() {
        let lab = Lab::new();
        let mut previous = 0;
        for percent in [25_u8, 50, 90] {
            let cut = lab.at(f64::from(percent) / 100.0);
            let game = lab.parse(&format!("cut-{percent}"), &lab.bytes[..cut]);
            let partial = game.partial.expect("partial");
            assert_eq!(partial.kind, PartialKind::Truncated);
            assert!(!partial.reached_end);
            assert!(!game.players.is_empty());
            assert!((partial.file_fraction * 100.0 - f32::from(percent)).abs() < 1.0);
            assert_eq!(partial.recording_fraction, None);
            assert!(game.ticks > previous, "more file, more match");
            previous = game.ticks;
        }
        // Recorded to the last tick, but never closed.
        let game = lab.parse("no-end-marker", &lab.bytes[..lab.end_marker()]);
        let partial = game.partial.clone().expect("partial");
        assert_eq!(partial.kind, PartialKind::Truncated);
        assert!(partial.reason.contains("no end marker"));
        lab.same_match("no-end-marker", &game);
    }

    #[test]
    #[ignore = "Set SDM_DAMAGED_DEMO to a real, intact CS2 demo"]
    fn junk_after_a_real_demo_changes_nothing() {
        let lab = Lab::new();
        for (name, junk) in [
            ("junk-noise", noise(1 << 20)),
            ("junk-zeroes", vec![0; 1 << 20]),
        ] {
            let mut bytes = lab.bytes.clone();
            bytes.extend(junk);
            let game = lab.parse(name, &bytes);
            assert_eq!(game.partial, None);
            lab.same_match(name, &game);
        }
    }

    #[test]
    #[ignore = "Set SDM_DAMAGED_DEMO to a real, intact CS2 demo"]
    fn damage_inside_a_real_demo_is_skipped_and_the_end_is_still_right() {
        let lab = Lab::new();
        for (name, bytes, sections) in [
            ("noise-4k", lab.patched(&[(0.3, noise(4096))]), 1),
            (
                "noise-3-places",
                lab.patched(&[(0.2, noise(2048)), (0.55, noise(8192)), (0.8, noise(3000))]),
                3,
            ),
            ("zeroes-256k", lab.patched(&[(0.6, vec![0; 256 * 1024])]), 1),
            (
                "zeroes-10-percent",
                lab.patched(&[(0.4, vec![0; lab.bytes.len() / 10])]),
                1,
            ),
        ] {
            let game = lab.parse(name, &bytes);
            let partial = game.partial.clone().expect("partial");
            assert_eq!(partial.kind, PartialKind::Corrupted, "{name}");
            assert_eq!(partial.skipped_sections, sections, "{name}");
            assert!(partial.skipped_ticks > 0 && partial.reached_end, "{name}");
            // Entity state is cumulative: once rebuilt from a full snapshot,
            // the end of the match reads exactly as in the intact demo. Only
            // somebody who came and went inside a skipped stretch is unknown.
            assert_eq!(game.ticks, lab.intact.ticks, "{name}");
            let json = |player: &Player| serde_json::to_string(player).expect("json");
            let same = game
                .players
                .iter()
                .filter(|player| lab.intact.players.iter().any(|p| json(p) == json(player)))
                .count();
            assert!(
                same + 1 >= lab.intact.players.len(),
                "{name}: {same} of {} players read as in the intact demo",
                lab.intact.players.len()
            );
            assert_eq!(game.teams[0].score, lab.intact.teams[0].score, "{name}");
            assert_eq!(game.teams[1].score, lab.intact.teams[1].score, "{name}");
            assert_eq!(game.completed_rounds, lab.intact.completed_rounds);
        }
    }

    #[test]
    #[ignore = "Set SDM_DAMAGED_DEMO to a real, intact CS2 demo"]
    fn voice_is_extracted_from_what_a_damaged_real_demo_still_holds() {
        let lab = Lab::new();
        let extract = |name: &str, bytes: &[u8]| {
            let path = lab.write(name, bytes);
            let output = lab.dir.join(format!("{name}-audio"));
            let _ = std::fs::remove_dir_all(&output);
            let writer = AudioWriter::new(&output, None).expect("writer");
            let parsed = run(&path, Some(writer)).unwrap_or_else(|e| panic!("{name}: {e:#}"));
            let segments = parsed
                .clips
                .iter()
                .filter(|clip| clip.kind == ClipKind::Segment)
                .count();
            let tracks = parsed.clips.len() - segments;
            eprintln!("{name}: {segments} clips, {tracks} tracks");
            // Every WAV on disk is complete and listed in the manifest.
            let listed: Vec<_> = parsed.clips.iter().map(|clip| clip.path.clone()).collect();
            let wavs: Vec<_> = files_in(&output)
                .into_iter()
                .filter(|file| file.extension().is_some_and(|e| e == "wav"))
                .collect();
            assert_eq!(wavs.len(), listed.len(), "{name}: stray or missing WAVs");
            for file in wavs {
                assert!(listed.contains(&file), "{name}: stray {}", file.display());
                let wav = hound::WavReader::open(&file).expect("complete wav");
                assert!(wav.duration() > 0, "{name}: empty {}", file.display());
            }
            assert!(output.join("clips.json").is_file(), "{name}: manifest");
            (segments, tracks)
        };
        let (all, tracks) = extract("voice-intact", &lab.bytes);
        assert!(all > 0, "the source demo must contain voice");
        let (half, half_tracks) = extract("voice-cut-50", &lab.bytes[..lab.at(0.5)]);
        assert!(half > 0 && half < all);
        assert!(half_tracks > 0 && half_tracks <= tracks);
        let (damaged, damaged_tracks) =
            extract("voice-noise-4k", &lab.patched(&[(0.3, noise(4096))]));
        assert!(damaged > half && damaged <= all + 1);
        assert_eq!(damaged_tracks, tracks);
    }

    #[test]
    #[ignore = "Set SDM_DAMAGED_DEMO to a real, intact CS2 demo"]
    fn a_real_demo_with_nothing_usable_fails_and_writes_nothing() {
        let lab = Lab::new();
        let path = lab.write(
            "sign-on-damaged",
            &lab.patched(&[(30_000.0 / lab.bytes.len() as f64, noise(512))]),
        );
        let output = lab.dir.join("sign-on-damaged-audio");
        let _ = std::fs::remove_dir_all(&output);
        let writer = AudioWriter::new(&output, None).expect("writer");
        let error = format!("{:#}", run(&path, Some(writer)).err().expect("unusable"));
        eprintln!("sign-on-damaged: {error}");
        assert!(error.starts_with("Nothing usable could be read from this demo."));
        assert!(!output.exists());
    }

    #[test]
    #[ignore = "Set SDM_DAMAGED_DEMO to a real, intact CS2 demo"]
    fn no_unmuted_copy_is_written_from_a_damaged_real_demo() {
        let lab = Lab::new();
        let mut padded = lab.bytes.clone();
        padded.extend(noise(4096));
        for (name, bytes) in [
            ("unmute-cut", lab.bytes[..lab.at(0.5)].to_vec()),
            ("unmute-unfinished", lab.bytes[..lab.end_marker()].to_vec()),
            ("unmute-junk", padded),
            ("unmute-noise", lab.patched(&[(0.3, noise(4096))])),
            ("unmute-zeroes", lab.patched(&[(0.6, vec![0; 65536])])),
        ] {
            let input = lab.write(name, &bytes);
            let output = lab.dir.join(format!("{name}-unmuted.dem"));
            let _ = std::fs::remove_file(&output);
            let error = crate::unmute::unmute(
                &input,
                &output,
                Arc::new(AtomicBool::new(false)),
                Arc::new(|_| {}),
            )
            .err()
            .unwrap_or_else(|| panic!("{name}: an unmuted copy was written"));
            eprintln!("{name}: {error:#}");
            assert!(
                format!("{error:#}").starts_with("No unmuted copy was written"),
                "{name}"
            );
            assert!(!output.exists(), "{name}");
            assert!(
                !files_in(&lab.dir)
                    .iter()
                    .any(|file| file.extension().is_some_and(|e| e == "partial")),
                "{name}: partial output left behind"
            );
        }
    }
}
