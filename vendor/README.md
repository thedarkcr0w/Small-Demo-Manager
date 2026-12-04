# source2-demo 0.5.10

This is the crates.io 0.5.10 source snapshot, retaining its MIT / Apache-2.0
licenses. Local patches are tracked here rather than modifying a Cargo cache:

* CS2 string-table decoding is limited to `instancebaseline` and `userinfo`,
  preserving all table indices. Resource/engine tables are not match data and
  their binary keys must not be interpreted as null-terminated text. Empty
  string-table payloads are ignored. This matches demoinfocs-golang's policy.
* A zero final-file-info offset is accepted for streaming/server/POV recordings;
  no fabricated player or score data is supplied. Actual parsed ticks and the
  recorded server tick interval determine duration.
* Packet message lengths are checked against the remaining payload before
  allocation/read. The application reads the outer command envelopes itself
  (`src/demo_stream.rs`) and feeds the decoder; see the damaged-demo patches
  below.
* Preserve the recorded polymorphic game-mode selector instead of discarding
  it. Decode nested game-mode fields against the declared derived serializer
  (wire selector zero = base, 1..N = derived types). This fixes Deathmatch and
  AnimGraph2 protocol fixtures with an empty `CCSGameModeRules` base serializer.
* Decode `fixed8` / `fixed16` / `fixed32` integer fields (including array and
  vector elements) as raw bits instead of varints, keeping each field's
  declared integer type and sign-extending signed fields. The 2026-11-11 CS2
  update started sending `CCSPlayerController` fields such as
  `m_recentKillQueue` (`uint8[8]`) and `m_iCompetitiveRankType` this way, and a
  varint read of values >= 128 desynced the entity stream. Matches
  demoinfocs-golang v5.3.0 (#764 / #765).
* Demo writer: after rewriting, header bytes 12..16 are repointed at the
  closing `DemSpawnGroups` command, as bytes 8..12 already were for
  `DemFileInfo`. Upstream copied the input value, which goes stale as soon as
  any earlier payload changes size. An unchanged stream is still reproduced
  byte for byte.
* Demo writer: entity fields are decoded with the polymorphic game-mode
  selector (see above) instead of always the base serializer. Entities the
  rewriter neither tracks nor rewrites keep their baseline state and recorded
  selectors so their nested fields are skipped with the right serializer.
  Replacement values are still encoded with the base serializer, so do not
  rewrite fields nested under `m_pGameModeRules`.

Damaged, unfinished and padded demos (cut-off downloads, recordings that were
never closed, junk after the end, overwritten or zero-filled stretches). The
application decides what such a demo is still good for; these patches make the
decoder safe to drive over one, and let it restart after damage:

* No length taken from the stream sizes an allocation or a read before it is
  checked against what is left. `SeekableReader` knows the stream length and
  `read_bytes` returns a short buffer at the end instead of zero padding;
  `SliceReader::read_bytes` / `read_bits_as_bytes` return nothing for a length
  beyond the data. `read_next_message` (both readers) and the demo writer's
  command reader fail with the new `ParserError::Truncated` for a command
  longer than the rest of the stream, where upstream decoded zeroes.
* Snappy blocks go through `stream::decompress_snappy` (re-exported as
  `reader::decompress_snappy`), which rejects a declared decompressed length
  the input could not expand to. `snap` allocates that length up front, up to
  4 GiB, from the first bytes of the block. Used for outer commands, string
  table creation and string table values, in the parser and the writer.
* `Parser::push_driven`, `push_command`, `end_tick`, `sign_on_complete` and
  `resync` (`parser/demo/push.rs`): the caller reads the commands and pushes
  them, with the same effect as `run_to_end`. After a command fails,
  `resync` drops the entity state so the next `DemFullPacket` pushed rebuilds
  it. Instance baselines are kept: CS2 full packets carry an empty
  `CDemoStringTables`, so nothing sends them again. An `instancebaseline`
  update that fails half-way is rolled back for the same reason.
* Entity data is checked instead of trusted (`ParserError::CorruptData`): an
  entity index beyond the table, a class id that does not exist, an update for
  an entity that was never created, and entity data that is not consumed to
  within its last byte (read past the end, or eight or more bits left). The
  last one catches a desynchronised bitstream whose reads all "succeeded";
  every packet of a real demo ends within seven bits of its data. The demo
  writer applies the index and end-of-data checks too, so nothing is rewritten
  from entity data that desynchronised.
* Panics on malformed input replaced by errors: a full packet without its
  string tables or packet, a class without a serializer, a string table update
  for a table that does not exist, an undecompressable string table value
  (`StringTableError::CorruptEntry`), a file-info offset at or past the end of
  the file, and an unparsable build number in the server's game directory. A
  string table update may not announce more entries than its data can hold
  (three bits each); zero bits otherwise appended rows until memory ran out.
  The field decoder still indexes and unwraps on the assumption of a
  well-formed stream. The application runs each command under `catch_unwind`
  and treats a panic as a failed command.

Application-side compatibility handling additionally derives round results
only from observed, stable-roster score increments when modern demos omit
`round_start` / `round_end`, and uses recorded `round_poststart` boundaries.
Voice packet offsets are cumulative end positions; only `num_packets` entries
are used, ignoring the engine's unused padding entries.

Validate changes with real demo fixtures as well as root crate tests before
updating this snapshot. The native application's personal-use license does not
replace this dependency's licenses.
