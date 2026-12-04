mod reading;

use crate::{
    audio::AudioWriter,
    demo_stream::{Command, DemoStream},
    files,
    model::*,
};
use anyhow::{Result, bail, ensure};
use reading::{Cause, Reading};
use source2_demo::{
    prelude::*,
    proto::{CDemoFileHeader, CSvcMsgServerInfo, CSvcMsgVoiceData},
    reader::SliceReader,
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    fmt,
    fs::File,
    io::BufReader,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub type Progress = Arc<dyn Fn(f32) + Send + Sync>;

pub struct Parsed {
    pub game: MatchData,
    pub clips: Vec<Clip>,
}

/// The decoder is fed by [`DemoStream`], which owns all file access.
type Decoder = Parser<'static, SliceReader<'static>>;
type Stream = DemoStream<BufReader<File>>;

/// An observer error that ends the parse. Every other error a command raises
/// is treated as damage to that command, and reading goes on after it.
#[derive(Debug)]
struct Fatal(String);

impl fmt::Display for Fatal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Fatal {}

fn fatal(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(Fatal(message.into()))
}

const CANCELLED: &str = "Operation cancelled";

/// Reads everything a demo still holds. A file that is cut off, has junk
/// after its end, or is damaged in the middle yields the match data that
/// could be decoded, with [`MatchData::partial`] saying what is missing.
///
/// `Err` is for demos with nothing to show: not a CS2 demo, cancelled, or
/// damaged before any player was recorded.
pub fn parse(
    path: &Path,
    cancel: Arc<AtomicBool>,
    progress: Progress,
    audio: Option<AudioWriter>,
) -> Result<Parsed> {
    // Sign-on data has no tick percentage. Show indeterminate progress instead
    // of a misleading 0%, and allow Cancel before the first normal tick.
    progress(-1.0);
    ensure!(!cancel.load(Ordering::Relaxed), CANCELLED);
    // Each command is decoded under its own catch_unwind; this one is for the
    // code around them. Nothing may unwind into the native event loop.
    match catch_unwind(AssertUnwindSafe(|| finish(path, cancel, progress, audio))) {
        Ok(result) => result,
        Err(_) => bail!(
            "The demo decoder stopped unexpectedly. Original demo was not changed; include this demo's build number when reporting compatibility issues"
        ),
    }
}

fn finish(
    path: &Path,
    cancel: Arc<AtomicBool>,
    progress: Progress,
    audio: Option<AudioWriter>,
) -> Result<Parsed> {
    let before = files::stamp(path)?;
    let Decoded {
        mut game,
        audio,
        voice,
    } = decode(path, cancel.clone(), progress.clone(), audio)?;
    // A partial result is worth showing once it names somebody. Before that
    // there is no match to speak of, and the reason it failed says more.
    if let Some(partial) = &game.partial {
        ensure!(
            !game.players.is_empty(),
            "Nothing usable could be read from this demo. {}",
            partial.reason
        );
    }
    ensure!(
        files::stamp(path)? == before,
        "Demo changed during parsing; result was not cached"
    );
    ensure!(!cancel.load(Ordering::Relaxed), CANCELLED);
    let clips = if let Some(audio) = audio {
        progress(-1.0);
        if let Some((skipped, error)) = voice {
            // Voice that cannot be decoded at all is a failed extraction, as
            // it always was; a few bad packets in a damaged demo are not.
            ensure!(!audio.is_empty(), "{error}");
            game.warnings.push(format!(
                "{skipped} voice packets could not be decoded and were left out. First problem: {error}"
            ));
        }
        // Clips decoded before any damage are kept, and the combined tracks
        // are mixed from them. A failure here removes what was written.
        audio.finish_cancellable(&game.players, &cancel)?
    } else {
        vec![]
    };
    progress(1.0);
    Ok(Parsed { game, clips })
}

struct Decoded {
    game: MatchData,
    audio: Option<AudioWriter>,
    /// Voice messages left out, and the first reason.
    voice: Option<(u32, String)>,
}

/// One pass over the file. Fails only where there is no demo to read or the
/// user cancelled; damage ends up in [`MatchData::partial`].
fn decode(
    path: &Path,
    cancel: Arc<AtomicBool>,
    progress: Progress,
    audio: Option<AudioWriter>,
) -> Result<Decoded> {
    let mut stream = DemoStream::open(path)?;
    let info = stream.file_info().unwrap_or_default();
    let warnings = if info.playback_ticks.is_none() {
        vec![
            "No final metadata block recorded; results cover the available demo stream only"
                .to_owned(),
        ]
    } else {
        vec![]
    };
    let recorded_ticks = info.playback_ticks.and_then(|t| u32::try_from(t).ok());
    let mut decoder = Parser::push_driven(info.clone());
    let observer = decoder.add_observer(MatchObserver {
        cancel: cancel.clone(),
        progress: progress.clone(),
        audio,
        total_ticks: info.playback_ticks().max(0) as u32,
        game: MatchData {
            parser_version: PARSER_VERSION.to_owned(),
            warnings,
            duration: info
                .playback_time
                .filter(|t| t.is_finite() && *t > 0.0)
                .map(f64::from),
            ..Default::default()
        },
        ..Default::default()
    });
    let mut reading = Reading::new(stream.len(), stream.declared_len());
    drive(&mut stream, &mut decoder, &observer, &mut reading, &cancel)?;
    // The last tick is closed and looked at only if every command of it was
    // applied: a half-applied one must not become anyone's final score.
    if reading.state_trusted {
        close_tick(&mut decoder, &observer, &mut reading)?;
    }

    let mut observer = observer.borrow_mut();
    let observer = &mut *observer;
    if decoder.context().game_build() != 0 {
        observer.game.game_build = decoder.context().game_build();
    }
    observer.game.ticks = observer.max_tick;
    if let Some(interval) = observer.game.tick_interval {
        observer.game.duration = Some(observer.max_tick as f64 * interval as f64);
    }
    let mut players: Vec<_> = observer.players.values().cloned().collect();
    players.sort_by(|a, b| {
        a.team
            .cmp(&b.team)
            .then(b.score.cmp(&a.score))
            .then(b.kills.cmp(&a.kills))
            .then(a.name.cmp(&b.name))
    });
    observer.game.players = players;

    let partial = reading.partial(
        observer.max_tick,
        recorded_ticks,
        observer.game.tick_interval,
    );
    if let Some(partial) = &partial {
        observer.game.warnings.insert(
            0,
            format!("Only part of this demo could be read. {}", partial.reason),
        );
    }
    observer.game.partial = partial;
    if reading.trailing_bytes > 0 {
        observer.game.warnings.push(format!(
            "Ignored {} bytes after the end of the recording that are not demo data",
            reading.trailing_bytes
        ));
    }
    if reading.unknown_commands > 0 {
        observer.game.warnings.push(format!(
            "Skipped {} demo commands of a type this version does not know",
            reading.unknown_commands
        ));
    }
    if observer.game.players.is_empty() {
        observer
            .game
            .warnings
            .push("No player-controller data was recorded in this demo".into());
    }
    if observer.game.tick_interval.is_none() {
        observer.game.warnings.push(
            "Tick interval is missing; voice timestamps cannot be calculated reliably".into(),
        );
    }
    if observer.game.rounds.is_empty() {
        observer.game.warnings.push(
            "No completed competitive rounds recorded; ADR and round timeline are unavailable"
                .into(),
        );
    }
    Ok(Decoded {
        game: observer.game.clone(),
        audio: observer.audio.take(),
        voice: observer
            .voice_error
            .take()
            .map(|error| (observer.voice_skipped, error)),
    })
}

enum Failure {
    Fatal(anyhow::Error),
    Decode(String),
    Panic(String),
}

/// Runs one decoder call. The vendored decoder indexes and unwraps on the
/// assumption of a well-formed stream, so on damaged input a panic is an
/// ordinary outcome: it is contained here and reported like a decode error.
fn guarded(call: impl FnOnce() -> Result<(), ParserError>) -> Result<(), Failure> {
    match catch_unwind(AssertUnwindSafe(call)) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(ParserError::ObserverError(error))) if error.is::<Fatal>() => {
            Err(Failure::Fatal(error))
        }
        Ok(Err(error)) => Err(Failure::Decode(error.to_string())),
        Err(payload) => Err(Failure::Panic(
            payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("no message")
                .to_owned(),
        )),
    }
}

/// Ends the current tick and takes the observer's snapshot of it. Only for
/// state that every command so far was applied to in full.
fn close_tick(
    decoder: &mut Decoder,
    observer: &Rc<RefCell<MatchObserver>>,
    reading: &mut Reading,
) -> Result<()> {
    let closed = guarded(|| decoder.end_tick()).and_then(|()| {
        // The snapshot walks the decoded entity state, so it is contained
        // like the decoding itself.
        guarded(|| {
            observer.borrow_mut().snapshot(decoder.context());
            Ok(())
        })
    });
    match closed {
        Ok(()) => {}
        Err(Failure::Fatal(error)) => return Err(error),
        Err(Failure::Decode(message)) => {
            reading.state_trusted = false;
            reading.problem(reading.good_end(), Cause::Decode(message));
        }
        Err(Failure::Panic(message)) => {
            reading.state_trusted = false;
            reading.problem(reading.good_end(), Cause::Panic(message));
        }
    }
    Ok(())
}

/// Feeds the decoder every command the file still holds.
///
/// At damage, decoding resumes from the next full snapshot: the entity and
/// string-table state the damage could have touched is thrown away and
/// rebuilt from it. What lies between is lost and counted, never guessed.
/// With no snapshot left, reading ends there and the result stays what was
/// decoded up to that point.
fn drive(
    stream: &mut Stream,
    decoder: &mut Decoder,
    observer: &Rc<RefCell<MatchObserver>>,
    reading: &mut Reading,
    cancel: &AtomicBool,
) -> Result<()> {
    loop {
        ensure!(!cancel.load(Ordering::Relaxed), CANCELLED);
        // After a failed command the search restarts right after it; after
        // damage to the framing, after the last command known to be good.
        let (offset, cause, search_from) = match stream.next() {
            Ok(None) => return Ok(()),
            // Behind the end marker only the framing is checked: the closing
            // metadata was read up front and nothing there is match data.
            Ok(Some(_)) if reading.marker_seen => continue,
            Ok(Some(command)) => {
                let Some(kind) = command.kind else {
                    reading.unknown_commands += 1;
                    continue;
                };
                observer.borrow_mut().read_fraction = reading.file_fraction(command.end);
                match guarded(|| decoder.push_command(kind, command.tick, &command.payload)) {
                    Ok(()) => {
                        reading.accepted(command.end, command.tick);
                        reading.marker_seen = kind == EDemoCommands::DemStop;
                        continue;
                    }
                    Err(Failure::Fatal(error)) => return Err(error),
                    Err(Failure::Decode(message)) => {
                        reading.state_trusted = false;
                        (command.offset, Cause::Decode(message), command.offset + 1)
                    }
                    Err(Failure::Panic(message)) => {
                        reading.state_trusted = false;
                        (command.offset, Cause::Panic(message), command.offset + 1)
                    }
                }
            }
            Err(damage) if reading.marker_seen => {
                // Junk after the end of the recording, unless the recording
                // goes on after it: then that was no end, and this is damage
                // like any other.
                let offset = damage.offset;
                match resume(stream, decoder, observer, reading, offset, cancel)? {
                    Some(packet) => {
                        reading.marker_seen = false;
                        reading.problem(offset, Cause::Framing(damage));
                        reading.resumed(packet.offset, packet.tick);
                        reading.accepted(packet.end, packet.tick);
                        reading.state_trusted = true;
                        continue;
                    }
                    None => {
                        reading.trailing_bytes = stream.len() - offset;
                        return Ok(());
                    }
                }
            }
            Err(damage) => (damage.offset, Cause::Framing(damage), reading.good_end()),
        };
        reading.problem(offset, cause);
        // Classes and serializers arrive once, during sign-on. Without them
        // nothing later can be decoded.
        let resumed = if decoder.sign_on_complete() {
            resume(stream, decoder, observer, reading, search_from, cancel)?
        } else {
            None
        };
        match resumed {
            Some(packet) => {
                reading.resumed(packet.offset, packet.tick);
                reading.accepted(packet.end, packet.tick);
                reading.state_trusted = true;
            }
            None => {
                reading.abandon();
                return Ok(());
            }
        }
    }
}

/// Restarts decoding from the first full snapshot at or after `from` that
/// the decoder accepts, and returns it.
fn resume(
    stream: &mut Stream,
    decoder: &mut Decoder,
    observer: &Rc<RefCell<MatchObserver>>,
    reading: &mut Reading,
    mut from: u64,
    cancel: &AtomicBool,
) -> Result<Option<Command>> {
    let mut starts_before = observer.borrow().round_starts;
    while let Some(packet) = stream.find_full_packet(from, reading.good_tick(), cancel)? {
        // Everything up to the damage was applied in full, so the tick it
        // interrupted is still worth a last look before its state is dropped.
        if reading.state_trusted {
            close_tick(decoder, observer, reading)?;
            starts_before = observer.borrow().round_starts;
        }
        reading.state_trusted = false;
        decoder.resync();
        observer.borrow_mut().lose_continuity();
        let pushed = guarded(|| {
            decoder.push_command(EDemoCommands::DemFullPacket, packet.tick, &packet.payload)
        });
        match pushed {
            Ok(()) => {
                observer
                    .borrow_mut()
                    .regain_continuity(decoder.context(), starts_before);
                return Ok(Some(packet));
            }
            Err(Failure::Fatal(error)) => return Err(error),
            // This snapshot is damaged as well; the next one may not be.
            Err(_) => from = packet.offset + 1,
        }
    }
    Ok(None)
}

struct MatchObserver {
    game: MatchData,
    players: BTreeMap<String, Player>,
    roster: HashMap<String, usize>,
    side_team: HashMap<u32, usize>,
    total_ticks: u32,
    max_tick: u32,
    current_round_start: u32,
    current_round: Option<u32>,
    /// The game's own count of round starts, as of the last snapshot.
    round_starts: Option<u32>,
    previous_scores: Option<[u32; 2]>,
    warmup: bool,
    live: bool,
    cancel: Arc<AtomicBool>,
    progress: Progress,
    last_progress: Instant,
    /// Share of the file read so far: progress for demos whose closing
    /// metadata, and with it the tick count, is missing.
    read_fraction: f32,
    audio: Option<AudioWriter>,
    /// Voice messages that could not be decoded, and the first reason.
    voice_skipped: u32,
    voice_error: Option<String>,
}

impl Default for MatchObserver {
    fn default() -> Self {
        Self {
            game: MatchData::default(),
            players: BTreeMap::new(),
            roster: HashMap::new(),
            side_team: HashMap::new(),
            total_ticks: 0,
            max_tick: 0,
            current_round_start: 0,
            current_round: None,
            round_starts: None,
            previous_scores: None,
            warmup: false,
            live: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(|_| {}),
            last_progress: Instant::now(),
            read_fraction: 0.0,
            audio: None,
            voice_skipped: 0,
            voice_error: None,
        }
    }
}

pub fn uint(entity: &Entity, name: &str) -> Option<u32> {
    match entity.get_property(name).ok()? {
        FieldValue::Unsigned8(v) => Some(*v as u32),
        FieldValue::Unsigned16(v) => Some(*v as u32),
        FieldValue::Unsigned32(v) => Some(*v),
        FieldValue::Unsigned64(v) => u32::try_from(*v).ok(),
        FieldValue::Signed8(v) => u32::try_from(*v).ok(),
        FieldValue::Signed16(v) => u32::try_from(*v).ok(),
        FieldValue::Signed32(v) => u32::try_from(*v).ok(),
        FieldValue::Signed64(v) => u32::try_from(*v).ok(),
        _ => None,
    }
}

fn text(entity: &Entity, name: &str) -> Option<String> {
    match entity.get_property(name).ok()? {
        FieldValue::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn flag(entity: &Entity, name: &str) -> Option<bool> {
    match entity.get_property(name).ok()? {
        FieldValue::Boolean(v) => Some(*v),
        _ => None,
    }
}

fn steam_id(entity: &Entity) -> Option<String> {
    match entity.get_property("m_steamID").ok()? {
        FieldValue::Unsigned64(v) if *v != 0 => Some(v.to_string()),
        _ => None,
    }
}

/// A communication mute is a property of the match, not of one snapshot: once
/// either controller field reports it, the player stays marked. The raw flags
/// keep their last non-zero value.
fn comm_mute(old: &Player, abuse_mute: Option<bool>, flags: Option<u32>) -> (bool, Option<u32>) {
    let flags = flags.filter(|flags| *flags != 0);
    (
        old.comm_muted || abuse_mute.unwrap_or(false) || flags.is_some(),
        flags.or(old.comm_mute_flags),
    )
}

fn event_int(event: &GameEvent<'_>, name: &str) -> Option<i32> {
    match event.get_value(name).ok()? {
        EventValue::Int(v) => Some(*v),
        EventValue::Byte(v) => Some(*v as i32),
        _ => None,
    }
}

impl MatchObserver {
    fn report_progress(&mut self, tick: u32) -> ObserverResult {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(fatal(CANCELLED));
        }
        if self.last_progress.elapsed() >= Duration::from_millis(100) {
            let recorded = tick > 0 && tick != u32::MAX;
            (self.progress)(if recorded && self.total_ticks > 0 {
                (tick as f32 / self.total_ticks as f32).clamp(0.0, 0.999)
            } else if recorded && self.read_fraction > 0.0 {
                self.read_fraction.clamp(0.0, 0.999)
            } else {
                -1.0
            });
            self.last_progress = Instant::now();
        }
        Ok(())
    }

    /// Part of the stream was skipped. A score that differs afterwards is not
    /// a round that was seen being won, so nothing is compared across the gap.
    fn lose_continuity(&mut self) {
        self.previous_scores = None;
    }

    /// Decoding restarted from a full snapshot at the current tick, after a
    /// gap before which the game had counted `starts_before` round starts.
    fn regain_continuity(&mut self, ctx: &source2_demo::Context, starts_before: Option<u32>) {
        self.snapshot(ctx);
        if self.round_starts.is_none() || self.round_starts != starts_before {
            // A round began inside the gap, and with it went the event that
            // says when. This tick is the earliest the round was observed.
            self.current_round_start = ctx.tick();
            if self.live && !self.warmup {
                self.current_round = self.game.completed_rounds.map(|n| n + 1);
            }
        }
    }

    fn snapshot(&mut self, ctx: &source2_demo::Context) {
        if let Ok(rules) = ctx.entities().get_by_class_name("CCSGameRulesProxy") {
            self.warmup = flag(rules, "m_pGameRules.m_bWarmupPeriod").unwrap_or(false);
            self.round_starts = uint(rules, "m_pGameRules.m_nRoundStartCount");
        }
        let controllers: Vec<_> = ctx
            .entities()
            .iter()
            .filter(|e| e.class().name() == "CCSPlayerController")
            .collect();
        // Existing roster members tell us which stable team occupies each side.
        // This works for halftime and every overtime switch without MR12 guesses.
        let mut votes = [[0_usize; 2]; 4];
        for entity in &controllers {
            let Some(side) = uint(entity, "m_iTeamNum").filter(|s| *s == 2 || *s == 3) else {
                continue;
            };
            if let Some(id) = steam_id(entity)
                && let Some(&team) = self.roster.get(&id)
            {
                votes[side as usize][team] += 1;
            }
        }
        for side in [2_u32, 3] {
            let v = votes[side as usize];
            if v[0] != v[1] {
                self.side_team.insert(side, usize::from(v[1] > v[0]));
            }
        }
        // Initial A/B labels are CT/T, then tracked by real roster identity.
        self.side_team.entry(3).or_insert(0);
        self.side_team.entry(2).or_insert(1);
        for entity in controllers {
            let Some(name) = text(entity, "m_iszPlayerName") else {
                continue;
            };
            let side = uint(entity, "m_iTeamNum");
            let steam = steam_id(entity);
            let key = steam
                .clone()
                .unwrap_or_else(|| format!("entity:{}:{name}", entity.index()));
            let old = self.players.get(&key).cloned().unwrap_or_default();
            let team = side
                .and_then(|s| self.side_team.get(&s).copied())
                .or(old.team);
            if !self.warmup
                && let (Some(id), Some(team)) = (&steam, team)
            {
                self.roster.entry(id.clone()).or_insert(team);
            }
            let stat = |suffix: &str| {
                uint(
                    entity,
                    &format!("m_pActionTrackingServices.m_matchStats.{suffix}"),
                )
            };
            let (comm_muted, comm_mute_flags) = comm_mute(
                &old,
                flag(entity, "m_bHasCommunicationAbuseMute"),
                uint(entity, "m_uiCommunicationMuteFlags"),
            );
            let player = Player {
                name,
                steam_id: steam,
                entity_index: Some(entity.index()),
                team,
                kills: stat("m_iKills").or(old.kills),
                deaths: stat("m_iDeaths").or(old.deaths),
                assists: stat("m_iAssists").or(old.assists),
                damage: stat("m_iDamage").or(old.damage),
                headshot_kills: stat("m_iHeadShotKills").or(old.headshot_kills),
                score: uint(entity, "m_iScore").or(old.score),
                bot: flag(entity, "m_bIsHLTV").unwrap_or(false)
                    || (old.bot && old.steam_id.is_none()),
                comm_muted,
                comm_mute_flags,
            };
            if player.team.is_some() {
                self.players.insert(key, player);
            }
        }
        for entity in ctx
            .entities()
            .iter()
            .filter(|e| e.class().name() == "CCSTeam")
        {
            let Some(side) = uint(entity, "m_iTeamNum") else {
                continue;
            };
            let Some(&team) = self.side_team.get(&side) else {
                continue;
            };
            if let Some(name) =
                text(entity, "m_szClanTeamname").or_else(|| text(entity, "m_szTeamname"))
            {
                self.game.teams[team].name = name;
            }
            if let Some(score) = uint(entity, "m_iScore") {
                self.game.teams[team].score = Some(score);
            }
        }
        if let (Some(a), Some(b)) = (self.game.teams[0].score, self.game.teams[1].score) {
            self.record_scores([a, b], ctx.tick());
        }
    }

    /// Recent CS2 recordings do not always transmit round_start/round_end.
    /// Record only observed +1 scoreboard transitions, never fill missing rounds
    /// by guessing winners from the final score or an assumed MR12 halftime.
    fn record_scores(&mut self, scores: [u32; 2], tick: u32) {
        let previous = self.previous_scores.replace(scores);
        if self.warmup {
            return;
        }
        let total = scores[0].saturating_add(scores[1]);
        self.game.completed_rounds = Some(total);
        let Some(previous) = previous else {
            return;
        };
        if !self.live || tick == u32::MAX {
            return;
        }
        let winner = if scores[0] == previous[0].saturating_add(1) && scores[1] == previous[1] {
            Some(0)
        } else if scores[1] == previous[1].saturating_add(1) && scores[0] == previous[0] {
            Some(1)
        } else {
            None
        };
        if let Some(winner) = winner
            && !self.game.rounds.iter().any(|r| r.number == total)
        {
            self.game.rounds.push(Round {
                number: total,
                start_tick: self.current_round_start,
                end_tick: tick,
                winner: Some(winner),
                reason: None,
            });
        }
    }
}

impl Observer for MatchObserver {
    fn interests(&self) -> Interests {
        Interests::ENTITY_STATE
            | Interests::STRING_TABLE_STATE
            | Interests::BASE_GAME_EVENT
            | Interests::SVC_MESSAGE
            | Interests::DEMO_MESSAGE
            | Interests::TICK_END
    }

    fn on_demo_command(
        &mut self,
        ctx: &source2_demo::Context,
        kind: EDemoCommands,
        bytes: &[u8],
    ) -> ObserverResult {
        self.report_progress(ctx.tick())?;
        if kind == EDemoCommands::DemFileHeader {
            let header = CDemoFileHeader::decode(bytes)?;
            if header
                .game
                .as_deref()
                .is_some_and(|game| !game.is_empty() && !matches!(game, "csgo" | "cs2"))
            {
                return Err(fatal(format!(
                    "This demo records {}, not Counter-Strike 2",
                    header.game()
                )));
            }
            self.game.game_build = header.build_num().max(0) as u32;
            self.game.network_protocol = header.patch_version.and_then(|v| u32::try_from(v).ok());
            self.game.map = header
                .map_name()
                .replace('\\', "/")
                .rsplit('/')
                .next()
                .unwrap_or("")
                .to_owned();
            self.game.server = header.server_name().to_owned();
        }
        Ok(())
    }

    fn on_svc_message(
        &mut self,
        ctx: &source2_demo::Context,
        kind: SvcMessages,
        bytes: &[u8],
    ) -> ObserverResult {
        match kind {
            SvcMessages::SvcServerInfo => {
                let info = CSvcMsgServerInfo::decode(bytes)?;
                if let Some(interval) = info
                    .tick_interval
                    .filter(|v| v.is_finite() && *v > 0.0 && *v < 1.0)
                {
                    self.game.tick_interval = Some(interval);
                }
                if !info.map_name().is_empty() {
                    self.game.map = info
                        .map_name()
                        .replace('\\', "/")
                        .rsplit('/')
                        .next()
                        .unwrap_or("")
                        .to_owned();
                }
                if !info.host_name().is_empty() {
                    self.game.server = info.host_name().to_owned();
                }
            }
            SvcMessages::SvcVoiceData => {
                if let Some(audio) = &mut self.audio {
                    // A voice message that does not decode costs that message,
                    // not the entity state: it is left out and counted.
                    let pushed = CSvcMsgVoiceData::decode(bytes)
                        .map_err(anyhow::Error::from)
                        .and_then(|msg| {
                            audio.push(msg, ctx.tick(), self.current_round, self.game.tick_interval)
                        });
                    if let Err(error) = pushed {
                        self.voice_skipped += 1;
                        self.voice_error.get_or_insert(format!("{error:#}"));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn on_tick_end(&mut self, ctx: &source2_demo::Context) -> ObserverResult {
        self.report_progress(ctx.tick())?;
        if ctx.tick() == u32::MAX {
            return Ok(());
        }
        self.max_tick = self.max_tick.max(ctx.tick());
        // One snapshot per recorded second, plus every round boundary.
        if ctx.tick().is_multiple_of(64) {
            self.snapshot(ctx);
        }
        Ok(())
    }

    fn on_game_event(
        &mut self,
        ctx: &source2_demo::Context,
        event: &GameEvent<'_>,
    ) -> ObserverResult {
        if std::env::var_os("SDM_TRACE_DEMO").is_some() && event.name().starts_with("round_") {
            eprintln!(
                "{} tick={} warmup={} live={} winner={:?}",
                event.name(),
                ctx.tick(),
                self.warmup,
                self.live,
                event_int(event, "winner")
            );
        }
        match event.name() {
            "round_announce_match_start" => {
                self.game.rounds.clear();
                self.roster.clear();
                self.side_team.clear();
                self.players.clear();
                self.live = true;
                self.current_round = Some(1);
                self.previous_scores = Some([0, 0]);
            }
            "round_start" | "round_poststart" => {
                self.snapshot(ctx);
                self.current_round_start = ctx.tick();
                if !self.warmup {
                    self.live = true;
                    self.current_round = self.game.completed_rounds.map(|n| n + 1);
                } else {
                    self.current_round = None;
                }
            }
            "round_end" => {
                self.snapshot(ctx);
                if self.warmup || !self.live {
                    return Ok(());
                }
                if let Some(round) = self.game.rounds.last_mut()
                    && Some(round.number) == self.game.completed_rounds
                {
                    round.end_tick = ctx.tick();
                    round.reason = event_int(event, "reason");
                }
            }
            "round_officially_ended" | "cs_win_panel_match" => self.snapshot(ctx),
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod damaged;

#[cfg(test)]
mod tests {
    use super::*;
    use source2_demo::{
        proto::CDemoFileInfo,
        writer::{write_demo_message, write_demo_message_with_compression},
    };

    fn minimal_demo(path: &Path, compressed_header: bool) {
        let mut bytes = b"PBDEMS2\0\0\0\0\0\0\0\0\0".to_vec();
        let header = CDemoFileHeader {
            map_name: Some("de_protocol_test".into()),
            server_name: Some("Fixture server".into()),
            ..Default::default()
        };
        write_demo_message_with_compression(
            &mut bytes,
            EDemoCommands::DemFileHeader,
            0,
            &header.encode_to_vec(),
            compressed_header,
        )
        .expect("header");
        write_demo_message(&mut bytes, EDemoCommands::DemSyncTick, 0, &[]).expect("sync");
        write_demo_message(&mut bytes, EDemoCommands::DemStop, 128, &[]).expect("stop");
        let info_offset = bytes.len() as u32;
        let info = CDemoFileInfo {
            playback_ticks: Some(128),
            playback_time: Some(2.0),
            ..Default::default()
        };
        write_demo_message(
            &mut bytes,
            EDemoCommands::DemFileInfo,
            128,
            &info.encode_to_vec(),
        )
        .expect("info");
        bytes[8..12].copy_from_slice(&info_offset.to_le_bytes());
        std::fs::write(path, bytes).expect("fixture");
    }

    #[test]
    fn reads_real_binary_protocol_headers_without_fabricating_stats() {
        for compressed in [false, true] {
            let dir = tempfile::tempdir().expect("dir");
            let path = dir.path().join("protocol.dem");
            minimal_demo(&path, compressed);
            let before = files::hash_file(&path).expect("hash");
            let parsed = parse(
                &path,
                Arc::new(AtomicBool::new(false)),
                Arc::new(|_| {}),
                None,
            )
            .expect("parse");
            assert_eq!(parsed.game.map, "de_protocol_test");
            assert_eq!(parsed.game.duration, Some(2.0));
            assert!(parsed.game.players.is_empty());
            assert!(parsed.game.rounds.is_empty());
            assert_eq!(parsed.game.teams[0].score, None);
            assert_eq!(files::hash_file(&path).expect("hash"), before);
        }
    }

    #[test]
    fn cancellation_reaches_the_parser_and_keeps_the_source() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("cancel.dem");
        minimal_demo(&path, false);
        let before = files::hash_file(&path).expect("hash");
        let result = parse(
            &path,
            Arc::new(AtomicBool::new(true)),
            Arc::new(|_| {}),
            None,
        );
        assert!(result.is_err());
        assert_eq!(files::hash_file(&path).expect("hash"), before);
    }

    #[test]
    fn cancellation_can_stop_preflight_before_the_first_tick() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("preflight.dem");
        minimal_demo(&path, false);
        let before = files::hash_file(&path).expect("hash");
        let cancel = Arc::new(AtomicBool::new(false));
        let signal = cancel.clone();
        let result = parse(
            &path,
            cancel,
            Arc::new(move |progress| {
                assert!(progress < 0.0, "preflight has no tick percentage");
                signal.store(true, Ordering::Relaxed);
            }),
            None,
        );
        assert!(format!("{:#}", result.err().expect("cancelled")).contains("cancelled"));
        assert_eq!(files::hash_file(&path).expect("hash"), before);
    }

    #[test]
    fn signon_progress_is_indeterminate_and_cancel_does_not_require_a_tick() {
        let values = Arc::new(std::sync::Mutex::new(Vec::new()));
        let output = values.clone();
        let mut observer = MatchObserver {
            total_ticks: 100,
            progress: Arc::new(move |value| output.lock().expect("progress").push(value)),
            last_progress: Instant::now() - Duration::from_secs(1),
            ..Default::default()
        };
        observer.report_progress(0).expect("signon");
        observer.last_progress = Instant::now() - Duration::from_secs(1);
        observer.report_progress(50).expect("recorded tick");
        assert_eq!(*values.lock().expect("progress"), [-1.0, 0.5]);
        observer.cancel.store(true, Ordering::Relaxed);
        assert!(observer.report_progress(0).is_err());
    }

    #[test]
    fn server_recording_without_a_final_info_offset_is_read_only_and_explicit() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("server.dem");
        minimal_demo(&path, false);
        let mut bytes = std::fs::read(&path).expect("read");
        bytes[8..12].fill(0);
        std::fs::write(&path, &bytes).expect("write");
        let before = files::hash_file(&path).expect("hash");
        let parsed = parse(
            &path,
            Arc::new(AtomicBool::new(false)),
            Arc::new(|_| {}),
            None,
        )
        .expect("parse");
        assert_eq!(parsed.game.map, "de_protocol_test");
        assert!(
            parsed
                .game
                .warnings
                .iter()
                .any(|w| w.contains("No final metadata"))
        );
        assert_eq!(files::hash_file(&path).expect("hash"), before);
    }

    #[test]
    fn communication_mutes_are_sticky_across_snapshots() {
        let clean = Player::default();
        assert_eq!(comm_mute(&clean, None, None), (false, None));
        assert_eq!(comm_mute(&clean, Some(false), Some(0)), (false, None));
        assert_eq!(comm_mute(&clean, Some(true), Some(0)), (true, None));
        assert_eq!(comm_mute(&clean, Some(false), Some(4)), (true, Some(4)));

        let muted = Player {
            comm_muted: true,
            comm_mute_flags: Some(4),
            ..Default::default()
        };
        // A later snapshot without the mute (or without the fields) keeps it.
        assert_eq!(comm_mute(&muted, Some(false), Some(0)), (true, Some(4)));
        assert_eq!(comm_mute(&muted, None, None), (true, Some(4)));
        assert_eq!(comm_mute(&muted, Some(true), Some(6)), (true, Some(6)));
    }

    #[test]
    fn round_results_use_observed_score_changes_not_generated_sequences() {
        let mut observer = MatchObserver {
            live: true,
            current_round_start: 10,
            ..Default::default()
        };
        observer.record_scores([0, 0], 10);
        observer.record_scores([1, 0], 100);
        observer.record_scores([1, 0], 101);
        observer.record_scores([1, 1], 200);
        assert_eq!(observer.game.rounds.len(), 2);
        assert_eq!(observer.game.rounds[0].winner, Some(0));
        assert_eq!(observer.game.rounds[1].winner, Some(1));
        observer.record_scores([3, 4], 500); // missing segment: do not fabricate its winners
        assert_eq!(observer.game.rounds.len(), 2);
        assert_eq!(observer.game.completed_rounds, Some(7));
    }
}
