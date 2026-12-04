//! Bookkeeping for one pass over a demo: what went wrong where, what was
//! skipped, and how that is reported. No I/O and no decoding happen here.

use crate::{
    demo_stream::{Damage, HEADER_BYTES},
    model::{PartialKind, PartialRead},
};

/// Why a command could not be used.
pub(super) enum Cause {
    /// No valid command starts where one should.
    Framing(Damage),
    /// The command is framed correctly but the decoder rejected its content.
    Decode(String),
    Panic(String),
}

struct Problem {
    offset: u64,
    tick: Option<u32>,
    cause: Cause,
    /// Decoding continued from a later full snapshot.
    resumed: bool,
}

impl Problem {
    fn kind(&self) -> PartialKind {
        match &self.cause {
            // A file that merely stops is only truncated if nothing readable
            // came after: a later snapshot means bytes were damaged instead.
            Cause::Framing(damage) if damage.cut_short && !self.resumed => PartialKind::Truncated,
            Cause::Framing(_) | Cause::Decode(_) => PartialKind::Corrupted,
            Cause::Panic(_) => PartialKind::DecoderPanic,
        }
    }

    fn sentence(&self) -> String {
        let at = match self.tick {
            Some(tick) => format!("byte {} (after tick {tick})", self.offset),
            None => format!("byte {}", self.offset),
        };
        match (&self.cause, self.kind()) {
            (Cause::Framing(damage), PartialKind::Truncated) => {
                format!("The file is cut off at {at}: {}.", damage.fault)
            }
            (Cause::Framing(damage), _) => {
                format!("The file is damaged at {at}: {}.", damage.fault)
            }
            (Cause::Decode(error), _) => {
                format!("The command at {at} could not be decoded: {error}.")
            }
            (Cause::Panic(message), _) => {
                format!("The decoder crashed on the command at {at}: {message}.")
            }
        }
    }
}

pub(super) struct Reading {
    file_len: u64,
    /// Size the header says the finished file has.
    declared_len: Option<u64>,
    /// End of the last command the decoder accepted, and its tick.
    good_end: u64,
    good_tick: Option<u32>,
    first: Option<Problem>,
    skipped_sections: u32,
    skipped_ticks: u32,
    lost_bytes: u64,
    /// Reading stopped at damage with no later snapshot to continue from.
    abandoned: bool,
    /// The end-of-recording command was decoded.
    pub marker_seen: bool,
    /// Bytes after the end of the recording that are not commands.
    pub trailing_bytes: u64,
    /// Correctly framed commands of a type this build does not know.
    pub unknown_commands: u32,
    /// Entity state reflects exactly the commands accepted so far. False
    /// between a command that failed part-way and the next full snapshot.
    pub state_trusted: bool,
}

impl Reading {
    pub fn new(file_len: u64, declared_len: Option<u64>) -> Self {
        Self {
            file_len,
            declared_len,
            good_end: HEADER_BYTES.min(file_len),
            good_tick: None,
            first: None,
            skipped_sections: 0,
            skipped_ticks: 0,
            lost_bytes: 0,
            abandoned: false,
            marker_seen: false,
            trailing_bytes: 0,
            unknown_commands: 0,
            state_trusted: true,
        }
    }

    /// The decoder accepted the command ending at `end`.
    pub fn accepted(&mut self, end: u64, tick: u32) {
        self.good_end = end;
        if tick != u32::MAX {
            self.good_tick = Some(tick);
        }
    }

    pub fn good_end(&self) -> u64 {
        self.good_end
    }

    pub fn good_tick(&self) -> Option<u32> {
        self.good_tick
    }

    pub fn problem(&mut self, offset: u64, cause: Cause) {
        self.first.get_or_insert(Problem {
            offset,
            tick: self.good_tick,
            cause,
            resumed: false,
        });
    }

    /// Decoding continues with the full snapshot at `offset`, after the
    /// problem reported last.
    pub fn resumed(&mut self, offset: u64, tick: u32) {
        if let Some(first) = &mut self.first
            && self.skipped_sections == 0
        {
            first.resumed = true;
        }
        self.skipped_sections += 1;
        self.lost_bytes += offset.saturating_sub(self.good_end);
        self.skipped_ticks += tick.saturating_sub(self.good_tick.unwrap_or(tick));
    }

    /// Nothing after the problem reported last can be read.
    pub fn abandon(&mut self) {
        self.abandoned = true;
        self.lost_bytes += self.file_len.saturating_sub(self.good_end);
    }

    pub fn file_fraction(&self, position: u64) -> f32 {
        let whole = self.file_len.max(self.declared_len.unwrap_or(0)).max(1);
        (position as f64 / whole as f64).clamp(0.0, 1.0) as f32
    }

    /// `None` for a demo read from its first command to its end marker.
    /// `recorded_ticks` comes from the closing metadata, if it was readable.
    pub fn partial(
        &self,
        last_tick: u32,
        recorded_ticks: Option<u32>,
        tick_interval: Option<f32>,
    ) -> Option<PartialRead> {
        let (kind, mut reason) = match &self.first {
            Some(first) => (first.kind(), first.sentence()),
            None if !self.marker_seen => (
                PartialKind::Truncated,
                "The recording has no end marker: it was never finished, or the end of the file is missing.".to_owned(),
            ),
            None => return None,
        };
        if self.skipped_sections > 0 {
            reason += &format!(
                " {} damaged section{}, {} of the match, {} skipped",
                self.skipped_sections,
                if self.skipped_sections == 1 { "" } else { "s" },
                span(self.skipped_ticks, tick_interval),
                if self.skipped_sections == 1 {
                    "was"
                } else {
                    "were"
                },
            );
            reason += if self.marker_seen {
                " and the rest was read to the end."
            } else if self.abandoned {
                "; after the last one nothing more could be read."
            } else {
                "; the recording then stops without an end marker."
            };
        } else if self.abandoned {
            reason += match kind {
                PartialKind::Truncated => " Everything before that was read.",
                _ => " Nothing after that could be read.",
            };
        }
        let whole = self.file_len.max(self.declared_len.unwrap_or(0)).max(1);
        let decoded = self.file_len.saturating_sub(self.lost_bytes);
        Some(PartialRead {
            kind,
            reason,
            last_tick,
            file_fraction: (decoded as f64 / whole as f64).clamp(0.0, 1.0) as f32,
            recording_fraction: recorded_ticks.filter(|total| *total > 0).map(|total| {
                (f64::from(last_tick.saturating_sub(self.skipped_ticks)) / f64::from(total))
                    .clamp(0.0, 1.0) as f32
            }),
            skipped_sections: self.skipped_sections,
            skipped_ticks: self.skipped_ticks,
            reached_end: self.marker_seen,
        })
    }
}

fn span(ticks: u32, tick_interval: Option<f32>) -> String {
    let Some(interval) = tick_interval else {
        return format!("{ticks} ticks");
    };
    let seconds = f64::from(ticks) * f64::from(interval);
    if seconds < 1.0 {
        "under a second".into()
    } else if seconds < 1.5 {
        "about 1 second".into()
    } else if seconds < 120.0 {
        format!("about {seconds:.0} seconds")
    } else {
        format!("about {:.0} minutes", seconds / 60.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo_stream::Fault;

    fn framing(offset: u64, cut_short: bool) -> Cause {
        Cause::Framing(Damage {
            offset,
            fault: if cut_short {
                Fault::EndsInPayload {
                    needs: 300,
                    remain: 12,
                }
            } else {
                Fault::BadNumber
            },
            cut_short,
        })
    }

    #[test]
    fn a_demo_read_to_its_end_marker_is_not_partial() {
        let mut reading = Reading::new(1000, Some(990));
        reading.accepted(980, 500);
        reading.marker_seen = true;
        // Junk after the end and unknown commands lose nothing of the match.
        reading.trailing_bytes = 4096;
        reading.unknown_commands = 3;
        assert_eq!(reading.partial(500, Some(500), None), None);
    }

    #[test]
    fn half_a_download_reports_half_a_file_and_no_recording_share() {
        // The header still promises 2000 bytes; 1000 arrived.
        let mut reading = Reading::new(1000, Some(2000));
        reading.accepted(988, 640);
        reading.problem(988, framing(988, true));
        reading.abandon();
        let partial = reading
            .partial(640, None, Some(1.0 / 64.0))
            .expect("partial");
        assert_eq!(partial.kind, PartialKind::Truncated);
        assert_eq!(partial.last_tick, 640);
        assert!((partial.file_fraction - 0.494).abs() < 0.001);
        assert_eq!(partial.recording_fraction, None);
        assert_eq!((partial.skipped_sections, partial.reached_end), (0, false));
        assert_eq!(
            partial.reason,
            "The file is cut off at byte 988 (after tick 640): a command needs 300 bytes but the file has only 12 left. Everything before that was read."
        );
    }

    #[test]
    fn an_unfinished_recording_is_truncated_without_any_damage() {
        let mut reading = Reading::new(5000, None);
        reading.accepted(5000, 320);
        let partial = reading.partial(320, None, None).expect("partial");
        assert_eq!(partial.kind, PartialKind::Truncated);
        assert_eq!(partial.file_fraction, 1.0);
        assert!(partial.reason.contains("no end marker"));
        assert!(!partial.reached_end);
    }

    #[test]
    fn skipped_damage_counts_bytes_and_ticks_between_good_data() {
        let mut reading = Reading::new(10_000, Some(9_980));
        reading.accepted(2_000, 100);
        // Looks like a cut at first, but a snapshot follows: it was damage.
        reading.problem(2_000, framing(2_000, true));
        reading.resumed(3_000, 164);
        reading.accepted(6_000, 400);
        reading.problem(6_010, Cause::Panic("index out of bounds".into()));
        reading.resumed(6_500, 420);
        reading.accepted(9_980, 640);
        reading.marker_seen = true;
        let partial = reading
            .partial(640, Some(640), Some(1.0 / 64.0))
            .expect("partial");
        assert_eq!(partial.kind, PartialKind::Corrupted, "first problem wins");
        assert_eq!(partial.skipped_sections, 2);
        assert_eq!(partial.skipped_ticks, 64 + 20);
        assert!((partial.file_fraction - 0.85).abs() < 1e-6);
        assert_eq!(partial.recording_fraction, Some((640.0 - 84.0) / 640.0));
        assert!(partial.reached_end);
        assert_eq!(
            partial.reason,
            "The file is damaged at byte 2000 (after tick 100): a command needs 300 bytes but the file has only 12 left. 2 damaged sections, about 1 second of the match, were skipped and the rest was read to the end."
        );
    }

    #[test]
    fn damage_with_nothing_readable_after_it_ends_the_read() {
        let mut reading = Reading::new(10_000, None);
        reading.accepted(4_000, 900);
        reading.problem(4_000, Cause::Decode("invalid wire type".into()));
        reading.abandon();
        let partial = reading.partial(900, Some(1800), None).expect("partial");
        assert_eq!(partial.kind, PartialKind::Corrupted);
        assert_eq!(partial.file_fraction, 0.4);
        assert_eq!(partial.recording_fraction, Some(0.5));
        assert_eq!(
            partial.reason,
            "The command at byte 4000 (after tick 900) could not be decoded: invalid wire type. Nothing after that could be read."
        );

        let mut crashed = Reading::new(10_000, None);
        crashed.problem(16, Cause::Panic("boom".into()));
        crashed.abandon();
        let partial = crashed.partial(0, None, None).expect("partial");
        assert_eq!(partial.kind, PartialKind::DecoderPanic);
        assert!(
            partial
                .reason
                .starts_with("The decoder crashed on the command at byte 16: boom.")
        );
    }

    #[test]
    fn skipped_time_is_worded_for_people() {
        assert_eq!(span(900, None), "900 ticks");
        assert_eq!(span(10, Some(1.0 / 64.0)), "under a second");
        assert_eq!(span(3840, Some(1.0 / 64.0)), "about 60 seconds");
        assert_eq!(span(19200, Some(1.0 / 64.0)), "about 5 minutes");
    }
}
