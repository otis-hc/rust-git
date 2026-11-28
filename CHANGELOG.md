# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/)
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Pre-1.0, a minor bump (`0.x`) is where breaking changes land; patch releases stay
compatible.

## [Unreleased]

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
