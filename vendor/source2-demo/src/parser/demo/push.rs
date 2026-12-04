//! Driving the parser one demo command at a time.
//!
//! [`DemoRunner`](crate::DemoRunner) reads the command stream itself and stops
//! at the first thing it cannot read. A caller that reads the commands itself
//! can decide what a damaged demo is still good for: it feeds the commands it
//! trusts, and after a bad one skips ahead to the next full packet.

use crate::error::ParserError;
use crate::parser::demo::DemoMessages;
use crate::parser::Parser;
use crate::proto::*;
use crate::reader::*;
use crate::Entities;

impl Parser<'static, SliceReader<'static>> {
    /// Creates a parser with no input of its own, to be fed with
    /// [`push_command`](Parser::push_command).
    ///
    /// `replay_info` is the demo's closing `CDemoFileInfo` if the caller could
    /// read it, or the default when the demo has none.
    pub fn push_driven(replay_info: CDemoFileInfo) -> Self {
        let last_tick = replay_info.playback_ticks() as u32;
        Parser {
            reader: SliceReader::new(&[]),
            field_reader: FieldReader::default(),
            observers: Vec::default(),
            observer_masks: Vec::default(),
            global_mask: crate::Interests::empty(),
            #[cfg(feature = "dota")]
            combat_log: Default::default(),
            #[cfg(feature = "deadlock")]
            citadel_combat_log: Default::default(),
            prologue_completed: false,
            skip_deltas: false,
            context: crate::Context::new(replay_info.clone()),
            replay_info,
            last_tick,
            _phantom: std::marker::PhantomData,
        }
    }
}

impl<'a, R> Parser<'a, R>
where
    R: BitsReader + MessageReader,
{
    /// Applies one decompressed demo command, exactly as
    /// [`run_to_end`](crate::DemoRunner::run_to_end) would have: sign-on
    /// commands up to and including `DemSyncTick` carry no tick, later ones
    /// open their tick first.
    ///
    /// After an error the entity state may be half applied. Either stop, or
    /// call [`resync`](Parser::resync) and continue from a `DemFullPacket`.
    pub fn push_command(
        &mut self,
        msg_type: EDemoCommands,
        tick: u32,
        payload: &[u8],
    ) -> Result<(), ParserError> {
        if !self.prologue_completed {
            self.on_demo_command(msg_type, payload)?;
            if msg_type == EDemoCommands::DemSyncTick {
                self.prologue_completed = true;
            }
            return Ok(());
        }
        self.on_tick_start(tick)?;
        self.on_demo_command(msg_type, payload)
    }

    /// Closes the tick of the last pushed command. Call it once after the
    /// final command, and before [`resync`](Parser::resync) when the commands
    /// pushed so far were all good.
    pub fn end_tick(&mut self) -> Result<(), ParserError> {
        self.on_tick_end()
    }

    /// Whether sign-on finished: classes, serializers and game-event
    /// descriptors are known. They are sent only once, so a demo damaged
    /// before this point cannot be decoded past the damage.
    pub fn sign_on_complete(&self) -> bool {
        self.prologue_completed
    }

    /// Drops the entity state, which a damaged or skipped stretch of the
    /// stream leaves wrong, so that the next `DemFullPacket` pushed rebuilds
    /// it. No tick is open afterwards, so the abandoned tick is never
    /// reported as ended.
    ///
    /// Kept, because nothing later in the stream sends them again: classes,
    /// serializers and game-event descriptors (see
    /// [`sign_on_complete`](Parser::sign_on_complete)), and the instance
    /// baselines. Baselines are added as new classes first appear, and CS2
    /// full packets carry no string tables, so a class first seen inside the
    /// skipped stretch has none: its entities then lack the fields they never
    /// changed. Their values are missing, not wrong.
    pub fn resync(&mut self) {
        self.context.entities = Entities::default();
        self.context.last_full_packet_tick = u32::MAX;
        self.context.tick = u32::MAX;
        self.context.previous_tick = u32::MAX;
        self.context.net_tick = u32::MAX;
    }
}
