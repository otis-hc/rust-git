//! `git archive`: a tree as a ZIP, tar or tar.gz file, a chunk at a time.
//!
//! Archives are deterministic: entries come in path order, stamped with the time you give,
//! usually the commit's. ZIP entries are stored uncompressed, so a ZIP's length is known
//! before its first byte, as is a plain tar's.

mod tar;
mod zip;

use deflate_turbo::CompressStream;

use crate::object::{ObjectKind, TreeMode};
use crate::store::Store;
use crate::walk::{self, File};
use crate::{Error, Limits, Oid, Result};

/// How much output [`Archive::next`] gathers before returning it.
const CHUNK: usize = 64 * 1024;

/// An archive's file format.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ArchiveFormat {
    /// ZIP, with ZIP64 records past 65 535 entries; up to 4 GiB.
    Zip,
    /// POSIX pax tar.
    Tar,
    /// pax tar, gzipped.
    TarGz,
}

/// What each tree entry counts against [`ArchiveOptions::limit`] besides its path and
/// content: a tar header's size.
const ENTRY_COST: u64 = 512;

/// What to archive and how.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchiveOptions {
    /// The file format.
    pub format: ArchiveFormat,
    /// Put before every path, as `git archive --prefix`; usually a directory such as
    /// `project-1.0/`. It may not be absolute, hold a NUL or a `..` component, with `\`
    /// counting as a separator and `C:` naming a drive as they do on Windows.
    pub prefix: String,
    /// Every entry's modification time, in seconds since the Unix epoch.
    pub time: i64,
    /// Most bytes the archive may take in: file content, plus each file's path and 512 bytes
    /// for its header.
    pub limit: u64,
}

impl ArchiveOptions {
    /// Options for `format` with no prefix, the epoch as the time, and the default
    /// [`Limits::expanded_size`] as the limit.
    #[must_use]
    pub fn new(format: ArchiveFormat) -> Self {
        Self {
            format,
            prefix: String::new(),
            time: 0,
            limit: u64::try_from(Limits::default().expanded_size).unwrap_or(u64::MAX),
        }
    }
}

/// A tree's files as an archive, produced a chunk at a time so it never sits whole in memory.
///
/// ```
/// use rust_git::archive::{Archive, ArchiveFormat, ArchiveOptions};
/// use rust_git::object::{ObjectKind, TreeEntry, TreeMode, encode_tree};
/// use rust_git::store::{MemoryStore, Transaction, block_on, write_object};
///
/// let store = MemoryStore::new(rust_git::ObjectFormat::Sha256);
/// let zip = block_on(async {
///     let mut txn = store.begin();
///     let blob = write_object(&mut txn, ObjectKind::Blob, b"hello\n").await?;
///     let entry = TreeEntry { mode: TreeMode::Regular, name: b"hello.txt", oid: blob };
///     let tree = write_object(&mut txn, ObjectKind::Tree, &encode_tree(&[entry])).await?;
///     txn.finish().await?;
///
///     let mut archive = Archive::new(&store, tree, ArchiveOptions::new(ArchiveFormat::Zip)).await?;
///     let size = archive.size();
///     let mut zip = Vec::new();
///     while let Some(chunk) = archive.next().await? {
///         zip.extend(chunk);
///     }
///     assert_eq!(size, Some(zip.len() as u64));
///     Ok::<_, rust_git::Error>(zip)
/// })?;
/// assert!(zip.starts_with(b"PK\x03\x04"));
/// # Ok::<_, rust_git::Error>(())
/// ```
#[derive(Debug)]
pub struct Archive<'s, S> {
    store: &'s S,
    files: Vec<File>,
    position: usize,
    prefix: String,
    time: i64,
    len: Option<u64>,
    encoder: Encoder,
    done: bool,
}

#[derive(Debug)]
enum Encoder {
    Zip(zip::Writer),
    Tar(Option<Box<CompressStream>>),
}

impl<'s, S: Store + Sync> Archive<'s, S> {
    /// Plans an archive of every file below `tree`. Submodules are left out, as `git archive`
    /// leaves them.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a prefix or path that could escape the extraction directory,
    /// [`Error::TooLarge`] past `options.limit` or a ZIP's 4 GiB, and
    /// backend failures and corrupt trees.
    pub async fn new(store: &'s S, tree: Oid, options: ArchiveOptions) -> Result<Self> {
        let prefix = options.prefix.as_bytes();
        if escapes(prefix) {
            return Err(Error::Invalid("archive prefix"));
        }
        // Bounded by the limit before the walk, as a few small trees can nest millions of files.
        let entries = usize::try_from(options.limit / ENTRY_COST)
            .unwrap_or(usize::MAX)
            .min(Limits::default().objects);
        let path_bytes = usize::try_from(options.limit).unwrap_or(usize::MAX);
        let path_bytes = path_bytes.min(walk::MAX_PATH_BYTES);
        let files = walk::files_within(store, tree, entries, path_bytes).await?;
        // Git allows `\` in names, so a file can escape where the prefix alone can't.
        if files
            .iter()
            .any(|file| escapes(&[prefix, &file.path].concat()))
        {
            return Err(Error::Invalid("archive path"));
        }
        let total = files.iter().try_fold(0u64, |total, file| {
            let path = u64::try_from(file.path.len()).ok()?;
            total
                .checked_add(file.size)?
                .checked_add(path)?
                .checked_add(ENTRY_COST)
        });
        if total.is_none_or(|total| total > options.limit) {
            return Err(Error::TooLarge("archive content"));
        }
        let sizes = files.iter().map(|file| {
            (
                options.prefix.len().saturating_add(file.path.len()),
                file.size,
                file.mode,
            )
        });
        let len = match options.format {
            ArchiveFormat::Zip => Some(zip::len(sizes.map(|(name, size, _)| (name, size)))),
            ArchiveFormat::Tar => Some(tar::len(sizes)),
            ArchiveFormat::TarGz => None,
        };
        if options.format == ArchiveFormat::Zip && len.is_some_and(|len| len > u64::from(u32::MAX))
        {
            return Err(Error::TooLarge("ZIP archive past 4 GiB"));
        }
        let encoder = match options.format {
            ArchiveFormat::Zip => Encoder::Zip(zip::Writer::default()),
            ArchiveFormat::Tar => Encoder::Tar(None),
            ArchiveFormat::TarGz => Encoder::Tar(Some(Box::new(tar::gzip()))),
        };
        Ok(Self {
            store,
            files,
            position: 0,
            prefix: options.prefix,
            time: options.time,
            len,
            encoder,
            done: false,
        })
    }

    /// The archive's exact length in bytes, known up front for ZIP and plain tar.
    #[must_use]
    pub const fn size(&self) -> Option<u64> {
        self.len
    }

    /// How many files the archive holds.
    #[must_use]
    pub const fn files(&self) -> usize {
        self.files.len()
    }

    /// The next chunk of the archive, or `None` once it has all been returned.
    ///
    /// # Errors
    ///
    /// [`Error::Missing`] for a blob that vanished since planning, and backend failures.
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        if self.done {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(CHUNK);
        while out.len() < CHUNK
            && let Some(file) = self.files.get(self.position)
        {
            self.position = self.position.saturating_add(1);
            let body = walk::read_kind(self.store, file.oid, ObjectKind::Blob).await?;
            if u64::try_from(body.len()).ok() != Some(file.size) {
                return Err(Error::Corrupt("blob size"));
            }
            let entry = Entry {
                name: [self.prefix.as_bytes(), &file.path].concat(),
                mode: file.mode,
                body: &body,
                time: self.time,
            };
            match &mut self.encoder {
                Encoder::Zip(writer) => writer.entry(&entry, &mut out)?,
                Encoder::Tar(gzip) => tar::entry(&entry, gzip.as_deref_mut(), &mut out)?,
            }
        }
        if self.position >= self.files.len() {
            match &mut self.encoder {
                Encoder::Zip(writer) => writer.finish(&mut out)?,
                Encoder::Tar(gzip) => tar::finish(gzip.as_deref_mut(), &mut out)?,
            }
            self.done = true;
        }
        Ok(Some(out))
    }
}

/// Whether extracting `name` could write outside the extraction directory, with `\` counting
/// as a separator and `C:` naming a drive as they do on Windows.
fn escapes(name: &[u8]) -> bool {
    let separator = |byte: &u8| matches!(byte, b'/' | b'\\');
    name.first().is_some_and(separator)
        || matches!(name, [drive, b':', ..] if drive.is_ascii_alphabetic())
        || name.contains(&0)
        || name.split(separator).any(|part| part == b"..")
}

struct Entry<'a> {
    name: Vec<u8>,
    mode: TreeMode,
    body: &'a [u8],
    time: i64,
}

impl Entry<'_> {
    const fn unix_mode(&self) -> u32 {
        match self.mode {
            TreeMode::Executable => 0o100_755,
            TreeMode::Symlink => 0o120_777,
            _ => 0o100_644,
        }
    }
}
