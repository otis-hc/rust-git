# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/)
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Pre-1.0, a minor bump (`0.x`) is where breaking changes land; patch releases stay
compatible.

## [0.4.1] - 2026-12-23

### Added

- `walk::Log::limit`: the most commits a log may read before it fails with
  `Error::TooLarge`. With `path`, one `next` call could walk all of history,
  with no way to bound it.

### Changed

- `PackStream` holds about 41 bytes per object of the pack while it streams,
  and planning no longer lists every object twice. Peak memory for a pack of a
  million objects went from about 370 to 210 MiB.
- Walks, checks and peeling read commits and tags without copying their text,
  which could take several times the object's size.
- `diff::hunks`, `diff::edits` and `diff::trees` skip what both sides share
  before hashing lines or building paths, and hunks take less memory. The
  `diff` benchmark takes 12% less time (Intel(R) Core(TM) i7-8750H CPU @ 2.20GHz).
- Packs in side-band framing fill whole packets, instead of following each with
  a 21-byte one.

### Security

- Pushing refs with long, deeply nested names took one lookup per directory:
  one request of 64 MiB could cost 32 million lookups and over a GiB of memory.
  Lookups now grow with the number of refs, not the depth of their names.
- `CommandSession` searched every ref to answer each `ls-refs` for `HEAD`. One
  8 MiB request against 20,000 refs took 14 s, and now takes 0.13 s.
- `Advertisement::load` and `client::local_haves` read an annotated tag again
  for every ref to it. They now read each once.
- Annotated tags over 1 MiB are advertised without what they peel to, and
  `include-tag` leaves them out, as every advertisement read them whole.
  They can still be fetched by name.
- `cherry_pick` and `rebase` put a commit's whole subject in every conflict
  marker, so a 100 KB subject and 2,000 conflicts took 380 MiB. They now cut it
  to 100 characters.
- Diffs, merges and blame may search for a minimal edit script for a time that
  grows with the bytes of their input, not its lines. Two files of 16 MiB full
  of line breaks, 17 KB each in a pack, took 20 s to diff and now take 2.3 s.
- `blame` fails with `Error::TooLarge` past 2,097,152 lines, and `merge::trees`,
  `merge::commits`, `cherry_pick` and `rebase` treat such a file as a binary
  one. Each line takes up to 60 bytes of memory, and a peer can send a million
  lines in 1 KB.
- Ordering the deltas of a pack searched a table on every comparison. A pack of
  two million deltas resolves in 2.2 s instead of 5.7 s.

## [0.4.0] - 2026-12-17

### Added

- **Breaking:** `include-tag`, which v2 fetches accepted and ignored, so a fetch relying on it
  missed tags. v2 now honours it and v0 advertises it: packs add the annotated tags under
  `refs/tags/` that peel to an object they hold, as git does, when the new
  `PackOptions::tags` is `pack::Tags::Included`. Chains of tags are followed to any depth,
  reading each tag once, up to `PackOptions::limit` tags in all.
- `Report::confirms`: whether a push report accepts each update exactly once and names no
  other ref. `Report::is_ok` passes a report naming no refs, so a client checking only it
  took a server that answered nothing as having applied its push.

### Changed

- **Breaking:** `gc::live` and `gc::collect` take the commits of a shallow repository, whose
  parents alone may be missing, and fail with `Error::Missing` for any other missing object,
  removing nothing. They skipped every missing object, so collecting a store that had lost a
  commit or tree removed the history below it, which restoring that one object would have
  repaired. `gc::collect` also documents that it has no grace period, and how to keep
  force-pushed and deleted history recoverable.
- **Breaking:** `TachyonStore::snapshot` returns a `Result`, and it, `begin` and
  `TachyonTransaction::finish` fail once the handle's repository was removed, even if another
  was created under its id since. A cached handle could read or write the later repository,
  in its own object format, and a transaction could write rows after its repository was
  removed, which a later one under that id would find. Each id's generation is kept in a new
  table; repositories from before it are at generation 0.
- **Breaking:** `TachyonStore::transaction` takes the database transaction and a repository
  id, and finds the repository in that transaction, instead of being a method of a handle.
  Nothing tied the transaction to the handle's database, so one under the same id and
  generation in another database was written to, in the handle's object format.
- **Breaking:** `Transaction::remove_objects` must remove every object it is given that
  exists, as one kept, such as a delta base, would stay without the objects it links to.
- `Limits` documents what memory receiving a pack takes, as measured: about 200 bytes per
  object, and a `TachyonStore` transaction about 200 more until it commits, so the defaults
  let one pack take several GiB.
- Trees with a symlink that some filesystem reads as `.gitmodules` are invalid, as git's fsck
  makes them (`gitmodulesSymlink`), so pushes and `store::write_object` refuse them. Old git
  clients follow such a symlink out of the checkout.
- deflate-turbo 0.3, whose compressor clears only the table entries an input of up to 2 KiB
  used, not all of them: objects that small compress 1.5 to 5.6 times faster.
- glomar, the default hashing backend, moves to 0.6.

### Fixed

- `gc::collect` on a `TachyonStore` kept the delta bases of objects it kept, but not the
  trees, blobs and parents those bases link to. A ref update or a pushed commit naming such
  a base was accepted, as pushes take every stored object as complete, publishing history
  no clone could fetch. Objects left with a delta on a removed one are now rewritten whole,
  so everything collected goes. Collect again after upgrading to remove bases kept before.
- `TachyonSnapshot::stored` returned a row's bytes unchecked, and packs copy them without
  rebuilding the object, so a damaged row was served, under a fresh pack checksum. Rows now
  keep a CRC-32 of those bytes, in a new table, checked before packs copy them, as git checks
  pack entries it reuses. Rows from before it are rebuilt and hashed instead.
- Both stores accepted refs named as a directory of one another, such as `refs/heads/a` and
  `refs/heads/a/b`, which git can't hold side by side, so fetching both failed in git.
  `Transaction::update_refs` now refuses them with `Error::Invalid`, counting the batch's
  own deletions, and `server::apply_updates` reports it.
- `TachyonStore` left out of a commit's introduced objects a file whose id a gitlink at the
  same path in its first parent named, so a push turning a gitlink into a file of its id made
  clones and fetches miss the file. The index moves to a new table, so rows from before are
  no longer read and packs walk those commits' trees instead; `TachyonStore::init` and
  `create` drop the old table. Earlier versions, which don't read the new one, keep working
  on the same database.
- `MemoryStore` transactions that only added objects never conflicted with a concurrent
  `gc::collect`, so in either finishing order an added object could name one collected, and
  a ref to it was then accepted. Now whichever of the two finishes second fails.
- Shallow fetches by date or excluded ref counted only the commits they sent against
  `PackOptions::limit`, not those they reached and left out.
- Deepening a shallow clone up to its shallow commits stopped walking at
  `PackOptions::limit` commits and went on with those it had found, as if they were all.
  It now fails with `Error::TooLarge`.
- `PackStream::next` returned each object whole, however far past its 64 KiB chunks, and
  held it twice while doing so. Chunks now stop at 64 KiB.
- `Advertisement::load` failed for a repository with a ref to annotated tags nested 16 or
  more deep, so pushing one such chain broke every clone and fetch. That ref is now
  advertised unpeeled, and `client::local_haves` skips it instead of failing. Shallow cuts
  now peel wants as packs do, up to `PackOptions::limit` tags, where they skipped such a
  want while its pack followed it, sending its whole history to a shallow fetch.
- A shallow fetch read each of the client's shallow commits, and queued their parents, as
  often as it named them, and history walks serving fetches queued every parent of each
  commit before checking it was new, so memory could grow far past `PackOptions::limit`
  commits. Commits are now counted as they are queued, each once, and each `deepen-not` ref
  shares one walk of tags. Objects that indexed commits introduce count against the limit as
  they are found, not once all are gathered.
- `Transaction::update_refs` read, for each ref a batch created, as many refs as the batch
  deleted, so a batch of thousands of each took time quadratic in its size, holding the
  `TachyonStore` writer meanwhile. It now reads only the refs below each created name.
- `server::receive` stored the pack of a push with no ref updates or only deletions, objects
  no ref could name. It now ignores that pack, as git does.
- `PackDecoder::new` kept every entry inflated until `step` resolved it, so a push of a few
  hundred KiB of very compressible entries held its whole expanded size, up to
  `Limits::expanded_size`, in memory at once. Past 64 MiB, entries are now only checked when
  the pack is read, and inflated again when resolved.
- `PackDecoder` kept every delta base until all deltas on it were resolved, so a pack of a few
  hundred KiB could hold up to `Limits::expanded_size` in memory at once. It now resolves
  deltas depth first, keeps at most 64 MiB of bases, and drops the oldest past that to
  rebuild them from the pack when they are needed again, as git's `index-pack` does. Rebuilt
  bytes are bounded by `Limits::expanded_size` too.
- `pack::ingest` kept every link of every pushed object until the pack ended, so a push of a
  30 MiB tree naming 8 million absent objects took 7 s and over 800 MiB to refuse. Links
  are now read one at a time and those already resolved checked as they come, the rest can't
  outnumber the entries left, and such a push is refused at its first absent link.
- Tree checks collected every entry and a set of their names, using a few times the tree's
  size. They now stream, catching a file and a directory of one name as git's fsck does, with
  a stack of names that could still repeat.
- `object::compress` built a new compressor for each object, allocating and zeroing tables
  far larger than most objects, so writing a pack of small objects spent about 300 µs on
  each. One compressor is now kept per thread, which with deflate-turbo 0.3 brings a pack of
  200,000 tiny objects from about a minute to under a second.
- `PackDecoder` held 88 bytes per entry until resolved, where 64 do, so a pack of millions of
  tiny objects takes about a fifth less memory to read.
- Tar archives failed with `Error::TooLarge` for a time past 2242, which a ustar header can't
  hold. The time is now clamped, as `git archive` does.
- `Archive::new` accepted paths and prefixes starting with a drive such as `C:`, which Windows
  extractors take as absolute.

## [0.3.0] - 2026-12-09

### Changed

- **Breaking:** `TachyonStore` moves to tachyon-db 0.3, whose `Db` and `WriteTxn` its API
  takes. The file format and this crate's rows are unchanged, so existing databases open
  as they are.
- glomar, the default hashing backend, moves to 0.5.

### Fixed

- `PushCommands` waited for a pack after a shallow clone's push that only deletes refs: the
  client names its shallow commits first, which looked like an update.
- A commit or tag with no message and no blank line after its headers didn't parse, though
  git's fsck accepts it, so pushes and walks of histories holding one failed.
- A tag whose message held a NUL byte didn't parse; git refuses that only in commits.

## [0.2.1] - 2026-11-30

### Fixed

- `UploadSession` checked each `have` against every common commit found so far, so one
  request of 65 536 haves cost seconds of server CPU; the check is now a set lookup.
- `delta::apply` reserved the result length a delta declares before checking it, so a few
  bytes of delta could reserve up to the object size limit.
- A request trickled in a few bytes at a time cost time quadratic in its size, up to
  seconds for one `CommandSession` command: each call decoded the unfinished command again
  and copied what was left of the input. `CommandSession`, `UploadSession` and
  `FetchResponse` now scan each byte once and drain what they used.
- `FetchResponse` kept every `shallow` and `unshallow` line a server sent; past a million it
  now fails with `Error::TooLarge`.
- Each line diff could spend its 16M-step floor, so a merge of many small conflicting files,
  a `rebase`, a criss-cross `merge::commits` or a `blame` paid it per file or commit. They
  now share one floor, and each diff adds a share linear in its lines.
- `Archive::new` walked up to ten million files from a few small, deeply shared trees before
  checking `ArchiveOptions::limit`, taking seconds and a GiB of memory. The walk now stops at
  the limit.

### Changed

- `blame` no longer touches every traced line for each commit that leaves the file unchanged.
- `ArchiveOptions::limit` counts each file's path and 512 bytes for its header besides its
  content, so an archive of many empty files no longer passes it.

## [0.2.0] - 2026-11-28

### Added

- Protocol v2 for `git-upload-pack`: `Advertisement::upload_pack_v2` and `server::CommandSession`
  answer `ls-refs` and `fetch`, so `git` no longer falls back to v0. On the client,
  `Remote::v2`, `Remote::ls_refs_request` and `Remote::read_ls_refs`.
- Shallow clones, served and fetched: `pack::Shallow` and `pack::Deepen` cover `deepen`,
  `deepen-relative`, `deepen-since` and `deepen-not`, and `FetchResponse::update_shallow`
  applies the server's shallow updates. Pushes from a shallow clone name their shallow
  commits, and `receive` reads them into `PushRequest::shallow`. The server deepens only
  shallow commits the wants reach, so a client can't name a hidden one to be sent its history.
- The `merge` module: `bases` finds merge bases as `git merge-base --all` does, `commits`
  and `trees` merge three ways with a virtual base for criss-cross histories as git's `ort`
  does, `text` merges lines with conflict markers, and `cherry_pick` and `rebase` replay
  commits onto another. Results are written to a transaction and refs are left alone.
  Trees nested however deep merge without recursion, and `commits` stops with
  `Error::TooLarge` past 256 merges of merge bases.
- The `gc` module: `live` lists what refs reach and `collect` removes the rest.
- `Store::objects` and `Transaction::remove_objects`, optional backend methods that GC needs.
  `MemoryStore` and `TachyonStore` implement both; `TachyonStore` keeps the delta bases of
  the objects that stay.
- `TachyonSnapshot::get_ref` and `TachyonTransaction::get_mut` expose the database
  transaction, so callers can read and write tables of their own alongside a repository.
- `TachyonSnapshot::find_commits` finds commits by an abbreviated id.
- `TachyonStore::init` creates the tables, so `TachyonStore::open` works on a database without
  repositories.

### Changed

- `client::fetch_request` takes the local shallow commits and an optional `Deepen`,
  `Push::new` the local shallow commits, `pack::ingest` the commits whose parents a shallow
  pack leaves out, and `PackStream::new` a `Shallow`.
- `PackRequest` has a `shallow` field, `PushRequest` a `shallow` field and `Remote` a `v2`
  field.
- `TachyonTransaction` is `Sync`, so it works with the `walk`, `diff`, `blame`, `merge` and
  `gc` helpers that take a `Store + Sync`.

### Fixed

- Upload-pack answered clients that didn't ask for `multi_ack_detailed` as if they had; it now
  acknowledges only the first common commit for them, as git does.
- Receive-pack refused pushes from shallow clones, which send `shallow` lines before their
  commands.
- `TachyonSnapshot::find_commits` missed commits whose parents are missing, as in shallow
  clones.

## [0.1.0] - 2026-11-28

### Added

- Objects, trees, commits, tags and refs in SHA-1 and SHA-256 repositories,
  with SHA-1 collision detection on every object id.
- Pack v2 decoding with offset and reference deltas, thin packs included, and
  streamed pack writing that copies stored deltas without recompressing.
- A sans-IO smart protocol server (v0 and v1): ref advertisements, upload-pack
  negotiation with `side-band-64k`, and atomic receive-pack with
  `report-status`.
- A sans-IO client: advertisement parsing, fetch requests and responses, and
  pushes.
- Async `Store` and `Transaction` traits with blocking counterparts,
  `MemoryStore`, and `TachyonStore` behind the `tachyon-db` feature.
- History walks, Myers diffs with exact rename detection and git-style
  patches, first-parent blame, signed commit and tag payloads, and streamed
  zip, tar and tar.gz archives.
- Hashing backends `glomar` (default) and `rustcrypto`; enabling both is a compile error.
- A criterion benchmark, `benches/vs_git.rs`, timing clone, fetch, push, log, path log,
  diff, blame and archive on `TachyonStore` side by side with the `git` binary on one random
  repository.

### Changed

- Diffs stay minimal up to a cost budget scaled by input size; past it, very
  different large inputs get a valid but possibly longer edit script instead
  of quadratic time.
- Trees are rejected, as git's fsck rejects them, when an entry reads as `.git` on any
  filesystem (any case, NTFS `git~1` and trailing dots, spaces or `:` streams, HFS+ ignored
  code points, or after a `\`), when entries are out of git's order, or when a name repeats.
  Old repositories holding unsorted trees no longer load.
- Commits must list `tree`, `parent`s, one `author` and `committer` in that order, and tags
  `object`, `type`, a non-empty `tag` and an optional `tagger`, as git's fsck requires.
- `write_object` refuses bodies `object::valid` rejects.
- `TachyonStore` keeps compressed data of up to 1 KiB in the object's own row
  and reads rows in place, so most reads take one lookup and no copy. The
  storage layout changed; databases from earlier builds must be recreated.
- `TachyonStore` hashes only the objects it returns, not every delta base it
  rebuilds them from, and re-checks them with plain SHA-1: everything stored
  passed collision detection on the way in.
- `pack::Entry` fields are private, with getters, so only this crate can build
  one, and only after hashing its body with collision detection.
- `TachyonStore` indexes the trees and blobs each commit adds to its first
  parent, and packs use `Store::introduced` to skip walking indexed commits'
  trees. A transaction's indexing work is capped at twice the tree bytes it
  adds plus 128 KiB, so pushing commits over old trees can't make it diff and
  store large trees over and over; commits past the cap stay unindexed and
  packs walk their trees. The storage layout changed again.
- Zlib inflation reuses one decompressor per thread.
- `TachyonTransaction` holds inserted object rows back, up to 64 MiB of object data, and
  writes them in key order before any read of objects and on `finish`, so pages fill instead
  of splitting. Receiving a full push takes about a quarter less CPU in the store and writes
  a 14% smaller file.
- `FileChange::path`, `FileChange::old_path` and `walk::File::path` are bytes,
  as git names are; patch headers quote non-ASCII bytes in octal as git does,
  and ZIP archives mark only UTF-8 names as UTF-8.
- `walk::compare` stops where the two histories meet on stores that index
  generation numbers, instead of walking all of `base`'s history first, and
  returns `Error::Missing` for a missing `head`.

### Fixed

- Patch headers C-quote paths holding control characters, `"` or `\`, so a
  file name can no longer inject patch lines.
- `walk::compare` lists every ahead commit after its parents across merges.
- Distinct non-UTF-8 file names no longer collapse into one in diffs and
  archives.
- Delta and pack entry sizes past the platform's word size are rejected
  instead of silently dropping their high bits.
- Upload-pack planning stops walking once every wanted commit is reached or
  shared, instead of walking all of each have's history per request; a `have`
  naming a tree or blob is honored instead of failing as storage corruption.
- Thin-pack decoding asks for each missing base once, fixing quadratic time on
  packs with many absent bases.
- Identity names and emails drop `\n`, `<` and `>`, and tag names drop `\n`, as git does,
  so they can't add headers to the objects they're written into.
- `set_head`, server advertisements and `Remote::parse` refuse ref names `valid_ref_name`
  rejects, so a name can't add capabilities or pkt-lines or steer local ref updates;
  `Remote::parse` skips `.have` lines and ignores an invalid `symref=HEAD:` target.
- Fetch and push requests name only the parsed object format, not every `object-format=`
  capability the server sent.
- `walk::files` and `diff::trees` stop after a GiB of paths, so shared subtrees with long
  names can't make one tree expand into far more memory.
- `Archive::new` refuses a prefix that is absolute or holds a NUL or `..` component.
- `Archive::new` also refuses a file whose full name, prefix included, is absolute or holds a
  `..` component once `\` counts as a separator, as Windows extractors split paths there;
  git allows `\` in names, so `..\..\evil` could escape the extraction directory.
- `Report::parse` masks control characters in the peer's text as `?`, as remote errors
  already were, so printing a push report can't send escape sequences to a terminal.
- Blame reads each commit once, tar.gz no longer allocates a 64 KiB buffer per
  entry, and tree sorting no longer allocates per comparison.

[0.4.1]: https://crates.io/crates/rust-git/0.4.1
[0.4.0]: https://crates.io/crates/rust-git/0.4.0
[0.3.0]: https://crates.io/crates/rust-git/0.3.0
[0.2.1]: https://crates.io/crates/rust-git/0.2.1
[0.2.0]: https://crates.io/crates/rust-git/0.2.0
[0.1.0]: https://crates.io/crates/rust-git/0.1.0
