use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tachyon_db::{AsValue, Db, Key, ReadTxn, Ref, TableDef, Value, WriteTxn, record};

use super::{BlockingStore, BlockingTransaction, CommitNode, Info, Stored};
use crate::crypto::{CRC32, Checksum};
use crate::object::{self, Object, ObjectKind, TreeMode, parse_tree};
use crate::pack::Entry;
use crate::refs::{RefUpdate, valid_ref_name};
use crate::{Error, ObjectFormat, Oid, Result, delta};

/// Longest delta chain kept; a deeper delta is stored whole.
const MAX_DELTA_DEPTH: u8 = 50;
/// A delta stays a delta only if rebuilding it reads at most this much, unless the object is
/// itself this big, where storing it whole would cost more.
const MAX_DELTA_BASE: u64 = 16 << 20;
/// Largest object a row may claim, so a damaged row can't make a read allocate without bound.
const MAX_OBJECT: u64 = 512 << 20;
const CACHE_BYTES: usize = 16 << 20;
/// Stored data up to this size sits in the object's row, so reading it takes one lookup;
/// larger data goes to `DATA`, so [`info`](BlockingStore::info) never reads it.
const INLINE_DATA: usize = 1024;
/// Object bytes a transaction holds back before writing them.
const PENDING_BYTES: usize = 64 << 20;
/// Tree bytes a transaction may read to index what its commits introduce, beyond twice what
/// its new trees hold. Bounds the work and rows a push of commits over old trees can cause.
const INTRODUCED_SLACK: usize = 128 << 10;

record! {
    #[derive(Clone, Debug)]
    struct RepoRow => RepoView {
        format: String,
        head: String,
    }
}

record! {
    /// Its zlib stream is `data`, or in `DATA` under the same key when too large to inline.
    #[derive(Clone, Debug)]
    struct ObjectRow => ObjectView {
        kind: u8,
        size: u64,
        data_size: u64,
        base: Option<Vec<u8>>,
        depth: u8,
        data: Option<Vec<u8>>,
    }
}

record! {
    #[derive(Clone, Debug)]
    struct CommitRow => CommitView {
        tree: Vec<u8>,
        parents: Vec<Vec<u8>>,
        time: i64,
        generation: u64,
    }
}

type ObjectKey = (i64, Vec<u8>);

const REPOS: TableDef<i64, RepoRow> = TableDef::new("rust_git.repos");
const REFS: TableDef<(i64, String), [u8]> = TableDef::new("rust_git.refs");
const OBJECTS: TableDef<ObjectKey, ObjectRow> = TableDef::new("rust_git.objects");
const DATA: TableDef<ObjectKey, [u8]> = TableDef::new("rust_git.data");
const COMMITS: TableDef<ObjectKey, CommitRow> = TableDef::new("rust_git.commits");
/// The concatenated ids of [`Store::introduced`](super::Store::introduced), by commit. A
/// derived index: packs walk the trees of commits without a row, so dropping rows costs only
/// time. Its name carries a version, to bump when what rows hold changes, so that no version
/// reads another's rows, upgrading or rolling back.
const INTRODUCED: TableDef<ObjectKey, [u8]> = TableDef::new("rust_git.introduced.v1");
/// `INTRODUCED` before versioning, whose rows could leave out a file replacing a gitlink of
/// its id.
const INTRODUCED_V0: &str = "rust_git.introduced";
/// A CRC-32 of what packs copy from each object row, by object. Rows from before this table
/// have none, and are rebuilt and hashed instead.
const CHECKSUMS: TableDef<ObjectKey, u32> = TableDef::new("rust_git.checksums");
/// Bumped each time a repository id is created or removed, so a handle can't reach a later
/// repository under its id. Ids missing here are at generation 0.
const GENERATIONS: TableDef<i64, u64> = TableDef::new("rust_git.generations");

/// Repositories in a [tachyon-db](tachyon_db) database, any number to one file, each under an
/// id of the caller's choosing.
///
/// Reads go through a [`TachyonSnapshot`], which sees one committed state for as long as it
/// lives, and changes through a [`TachyonTransaction`]. Objects keep the zlib bytes a push
/// sent, deltas included, so serving them again copies instead of recompressing. Each commit
/// keeps the objects it adds to its first parent, so packs skip walking its tree, within a
/// budget per transaction that scales with the tree bytes it adds.
///
/// Every read rebuilds and hashes the object, and packs copy stored bytes only after checking
/// a CRC-32 kept with them, as git checks pack entries it reuses, so a damaged row is reported
/// instead of served. A handle stops working once its repository is removed, even if another
/// is created under the same id.
///
/// Calls block on the database; under an async runtime, run them on a blocking thread.
///
/// ```
/// use rust_git::store::{Store, TachyonStore, Transaction, block_on, write_object};
/// use rust_git::object::ObjectKind;
/// use rust_git::ObjectFormat;
/// use tachyon_db::{Db, Options};
///
/// let db = Db::in_memory(Options::default())?;
/// let tx = db.begin_write()?;
/// TachyonStore::create(&tx, 7, ObjectFormat::Sha256)?;
/// tx.commit()?;
///
/// let store = TachyonStore::open(&db, 7)?.unwrap();
/// let mut txn = store.begin()?;
/// let blob = block_on(write_object(&mut txn, ObjectKind::Blob, b"hi\n"))?;
/// block_on(txn.finish())?;
/// assert_eq!(block_on(store.snapshot()?.read(blob))?.unwrap().body, b"hi\n");
/// # Ok::<_, Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug)]
pub struct TachyonStore {
    db: Db,
    repo: i64,
    generation: u64,
    format: ObjectFormat,
}

impl TachyonStore {
    /// Creates the tables, so that [`open`](Self::open) works before any repository exists,
    /// and drops indexes older versions wrote that this one no longer reads.
    /// [`create`](Self::create) does this too.
    ///
    /// # Errors
    ///
    /// Database failures.
    pub fn init(tx: &WriteTxn) -> Result<()> {
        tx.delete_table(INTRODUCED_V0).map_err(Error::store)?;
        tx.open(REPOS).map_err(Error::store)?;
        tx.open(REFS).map_err(Error::store)?;
        tx.open(OBJECTS).map_err(Error::store)?;
        tx.open(DATA).map_err(Error::store)?;
        tx.open(COMMITS).map_err(Error::store)?;
        tx.open(INTRODUCED).map_err(Error::store)?;
        tx.open(CHECKSUMS).map_err(Error::store)?;
        tx.open(GENERATIONS).map_err(Error::store)?;
        Ok(())
    }

    /// Adds an empty repository `repo` whose `HEAD` points at `refs/heads/main`, inside the
    /// caller's transaction.
    ///
    /// # Errors
    ///
    /// [`Error::Store`] if `repo` exists already, and database failures.
    pub fn create(tx: &WriteTxn, repo: i64, format: ObjectFormat) -> Result<()> {
        // Readers can only open tables that exist.
        Self::init(tx)?;
        let mut repos = tx.open(REPOS).map_err(Error::store)?;
        if repos.contains_key(repo).map_err(Error::store)? {
            return Err(Error::store("repository exists already"));
        }
        let row = RepoRow {
            format: format.name().to_owned(),
            head: "refs/heads/main".to_owned(),
        };
        repos.insert(repo, row).map_err(Error::store)?;
        next_generation(tx, repo)
    }

    /// Removes repository `repo` and everything it holds, inside the caller's transaction.
    /// Returns whether it existed. Handles on it stop working.
    ///
    /// # Errors
    ///
    /// Database failures.
    pub fn remove(tx: &WriteTxn, repo: i64) -> Result<bool> {
        if !tx
            .open(REPOS)
            .map_err(Error::store)?
            .remove(repo)
            .map_err(Error::store)?
        {
            return Ok(false);
        }
        remove_under(tx, REFS, repo)?;
        remove_under(tx, OBJECTS, repo)?;
        remove_under(tx, DATA, repo)?;
        remove_under(tx, COMMITS, repo)?;
        remove_under(tx, INTRODUCED, repo)?;
        remove_under(tx, CHECKSUMS, repo)?;
        next_generation(tx, repo)?;
        Ok(true)
    }

    /// Repository `repo` of `db`, or `None` if it doesn't exist.
    ///
    /// # Errors
    ///
    /// Database failures.
    pub fn open(db: &Db, repo: i64) -> Result<Option<Self>> {
        Ok(Repo::find(&db.begin_read(), repo)?.map(|found| Self {
            db: db.clone(),
            repo,
            generation: found.generation,
            format: found.format,
        }))
    }

    /// The repository as last committed.
    ///
    /// # Errors
    ///
    /// [`Error::Store`] if the repository was removed, and database failures.
    pub fn snapshot(&self) -> Result<TachyonSnapshot> {
        let rx = self.db.begin_read();
        let repo = Repo::new(self);
        repo.check(&rx)?;
        Ok(TachyonSnapshot { rx, repo })
    }

    /// Starts a transaction, waiting for any other writer to finish.
    ///
    /// # Errors
    ///
    /// [`Error::Store`] if the repository was removed, and database failures.
    pub fn begin(&self) -> Result<TachyonTransaction> {
        let tx = self.db.begin_write().map_err(Error::store)?;
        let repo = Repo::new(self);
        repo.check(&tx)?;
        Ok(TachyonTransaction::new(tx, repo))
    }

    /// Changes repository `repo` inside `tx`, so the caller can write tables of its own in the
    /// same commit; take it back with [`into_inner`](TachyonTransaction::into_inner).
    ///
    /// The repository is looked up in `tx` itself, not through a handle, so it can't be one
    /// of another database that a handle was opened on.
    ///
    /// # Errors
    ///
    /// [`Error::Store`] if `tx` holds no repository `repo`, dropping `tx` and what it wrote,
    /// and database failures.
    pub fn transaction(tx: WriteTxn, repo: i64) -> Result<TachyonTransaction> {
        let found = Repo::find(&tx, repo)?.ok_or_else(|| Error::store("no such repository"))?;
        Ok(TachyonTransaction::new(tx, found))
    }
}

fn next_generation(tx: &WriteTxn, repo: i64) -> Result<()> {
    let mut generations = tx.open(GENERATIONS).map_err(Error::store)?;
    let next = generations
        .get(repo)
        .map_err(Error::store)?
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(Error::Corrupt("repository generation"))?;
    generations.insert(repo, next).map_err(Error::store)?;
    Ok(())
}

/// A [`TachyonStore`] repository as one committed state; see [`TachyonStore::snapshot`].
///
/// Keep it short-lived: the database can't reuse pages a snapshot still sees.
#[derive(Debug)]
pub struct TachyonSnapshot {
    rx: ReadTxn,
    repo: Repo,
}

impl TachyonSnapshot {
    /// The database snapshot, for reading tables of the caller's own at the same state.
    #[must_use]
    pub const fn get_ref(&self) -> &ReadTxn {
        &self.rx
    }

    /// Up to `limit` commits whose hex id starts with `prefix`, in id order; an abbreviated
    /// id is unambiguous when `limit` 2 finds one. A prefix that isn't lowercase hex no longer
    /// than an id matches nothing.
    ///
    /// # Errors
    ///
    /// Database failures.
    pub fn find_commits(&self, prefix: &str, limit: usize) -> Result<Vec<Oid>> {
        let format = self.repo.format;
        // Every match lies between the prefix padded with 0s and with fs to a whole id.
        let pad = |digit: char| {
            let mut hex = prefix.to_owned();
            let missing = format.hex_len().saturating_sub(prefix.len());
            hex.extend(std::iter::repeat_n(digit, missing));
            Oid::from_hex(hex.as_bytes()).filter(|oid| oid.format() == format)
        };
        let (Some(low), Some(high)) = (pad('0'), pad('f')) else {
            return Ok(Vec::new());
        };
        // Not COMMITS: it leaves out commits whose parents are missing, as in shallow clones.
        let table = self.rx.open(OBJECTS).map_err(Error::store)?;
        let mut found = Vec::new();
        for row in table.range(self.repo.key(low)..=self.repo.key(high)) {
            if found.len() >= limit {
                break;
            }
            let ((_, oid), row) = row.map_err(Error::store)?;
            if row.kind == ObjectKind::Commit.code() {
                found.push(stored_oid(&oid)?);
            }
        }
        Ok(found)
    }
}

/// A change to a [`TachyonStore`] repository; see [`TachyonStore::begin`]. Dropping it
/// discards the change.
pub struct TachyonTransaction {
    /// Behind a lock only to make the transaction `Sync`; `&mut self` paths skip it.
    tx: Mutex<WriteTxn>,
    repo: Repo,
    /// Commits added, indexed once the whole change is in.
    commits: HashMap<Oid, CommitNode>,
    /// Body bytes of the trees added.
    tree_bytes: usize,
    pending: Mutex<Pending>,
}

/// Object rows held back to write in key order, which fills pages instead of splitting them.
/// Every read of objects writes them first.
#[derive(Debug, Default)]
struct Pending {
    /// Each row and its checksum.
    rows: BTreeMap<Oid, (ObjectRow, u32)>,
    /// Stored data too large to inline, for `DATA`.
    data: BTreeMap<Oid, Vec<u8>>,
    bytes: usize,
}

impl std::fmt::Debug for TachyonTransaction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TachyonTransaction")
            .field("repo", &self.repo)
            .field("commits", &self.commits.len())
            .finish_non_exhaustive()
    }
}

impl TachyonTransaction {
    fn new(tx: WriteTxn, repo: Repo) -> Self {
        Self {
            tx: Mutex::new(tx),
            repo,
            commits: HashMap::new(),
            tree_bytes: 0,
            pending: Mutex::default(),
        }
    }

    /// The database transaction, for the caller's own tables. Objects added but not yet
    /// written are invisible to direct reads of this crate's tables.
    pub fn get_mut(&mut self) -> &mut WriteTxn {
        self.tx.get_mut().unwrap_or_else(PoisonError::into_inner)
    }

    fn tx(&self) -> MutexGuard<'_, WriteTxn> {
        self.tx.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Indexes what was added and returns the database transaction, uncommitted, for the
    /// caller to add its own writes and commit.
    ///
    /// # Errors
    ///
    /// [`Error::Store`] if the repository was removed meanwhile, and database failures.
    pub fn into_inner(self) -> Result<WriteTxn> {
        self.repo.check(&*self.tx())?;
        self.flush()?;
        self.index_commits()?;
        self.index_introduced()?;
        Ok(self.tx.into_inner().unwrap_or_else(PoisonError::into_inner))
    }

    /// Writes the held-back object rows. The lock is held throughout, so no read sees part.
    fn flush(&self) -> Result<()> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if pending.rows.is_empty() {
            return Ok(());
        }
        let key = |oid| self.repo.key(oid);
        let rows = std::mem::take(&mut pending.rows);
        self.tx()
            .open(CHECKSUMS)
            .map_err(Error::store)?
            .extend(
                rows.iter()
                    .map(|(oid, (_, checksum))| (key(*oid), *checksum)),
            )
            .map_err(Error::store)?;
        self.tx()
            .open(OBJECTS)
            .map_err(Error::store)?
            .extend(rows.into_iter().map(|(oid, (row, _))| (key(oid), row)))
            .map_err(Error::store)?;
        let data = std::mem::take(&mut pending.data);
        self.tx()
            .open(DATA)
            .map_err(Error::store)?
            .extend(data.into_iter().map(|(oid, data)| (key(oid), data)))
            .map_err(Error::store)?;
        pending.bytes = 0;
        drop(pending);
        Ok(())
    }

    /// Indexes what each added commit introduces until the tree reads pass the budget; the
    /// rest stay unindexed and packs walk their trees.
    fn index_introduced(&self) -> Result<()> {
        let mut budget = self
            .tree_bytes
            .saturating_mul(2)
            .saturating_add(INTRODUCED_SLACK);
        for (oid, node) in &self.commits {
            let parent = match node.parents.first() {
                Some(parent) => {
                    let found = match self.commits.get(parent) {
                        Some(found) => Some(found.tree),
                        None => self
                            .repo
                            .commit(&*self.tx(), *parent)?
                            .map(|found| found.tree),
                    };
                    let Some(tree) = found else { continue };
                    Some(tree)
                }
                None => None,
            };
            let Some(ids) = self
                .repo
                .introduced(&*self.tx(), node.tree, parent, &mut budget)?
            else {
                break;
            };
            self.tx()
                .open(INTRODUCED)
                .map_err(Error::store)?
                .insert(self.repo.key(*oid), ids.as_slice())
                .map_err(Error::store)?;
        }
        Ok(())
    }

    /// Indexes the commits added, parents before children. A commit whose parent has no
    /// generation, as after a hole in history, gets none either and stays unindexed.
    fn index_commits(&self) -> Result<()> {
        let mut generations: HashMap<Oid, Option<u64>> = HashMap::new();
        let mut stack: Vec<Oid> = self.commits.keys().copied().collect();
        while let Some(oid) = stack.last().copied() {
            let Some(node) = self.commits.get(&oid) else {
                stack.pop();
                continue;
            };
            if generations.contains_key(&oid) {
                stack.pop();
                continue;
            }
            let pending: Vec<Oid> = node
                .parents
                .iter()
                .filter(|parent| {
                    self.commits.contains_key(parent) && !generations.contains_key(parent)
                })
                .copied()
                .collect();
            if !pending.is_empty() {
                stack.extend(pending);
                continue;
            }
            let mut generation = Some(0u64);
            for parent in &node.parents {
                let found = match generations.get(parent) {
                    Some(found) => *found,
                    None => self
                        .tx()
                        .get(COMMITS, self.repo.key(*parent))?
                        .map(|row| row.generation),
                };
                generation = generation
                    .zip(found)
                    .map(|(highest, found)| highest.max(found));
            }
            let generation = generation.and_then(|highest| highest.checked_add(1));
            if let Some(generation) = generation {
                let row = CommitRow {
                    tree: node.tree.as_bytes().to_vec(),
                    parents: node
                        .parents
                        .iter()
                        .map(|parent| parent.as_bytes().to_vec())
                        .collect(),
                    time: node.time,
                    generation,
                };
                self.tx()
                    .open(COMMITS)
                    .map_err(Error::store)?
                    .insert(self.repo.key(oid), row)
                    .map_err(Error::store)?;
            }
            generations.insert(oid, generation);
            stack.pop();
        }
        Ok(())
    }
}

/// What reads need of either transaction type, which share these methods but not a trait.
trait Source {
    /// A row, or `None` from a table older databases lack.
    fn get<K: Key + ?Sized, V: Value + ?Sized>(
        &self,
        table: TableDef<K, V>,
        key: impl AsValue<K>,
    ) -> Result<Option<V::Owned>>;

    fn refs(&self, repo: i64) -> Result<BTreeMap<String, Oid>>;

    /// Every object's id, delta base and depth, by id.
    fn objects(&self, repo: i64) -> Result<Vec<(Oid, Option<Oid>, u8)>>;

    /// An object's row, to read in place.
    fn object(&self, key: &ObjectKey) -> Result<Option<Ref<ObjectKey, ObjectRow>>>;
}

macro_rules! source {
    ($($ty:ty),*) => {$(
        impl Source for $ty {
            fn get<K: Key + ?Sized, V: Value + ?Sized>(
                &self,
                table: TableDef<K, V>,
                key: impl AsValue<K>,
            ) -> Result<Option<V::Owned>> {
                match self.open(table) {
                    Ok(table) => table.get(key).map_err(Error::store),
                    Err(tachyon_db::Error::TableNotFound(_)) => Ok(None),
                    Err(error) => Err(Error::store(error)),
                }
            }

            fn refs(&self, repo: i64) -> Result<BTreeMap<String, Oid>> {
                let table = self.open(REFS).map_err(Error::store)?;
                let mut refs = BTreeMap::new();
                for row in table.range((repo, String::new())..) {
                    let ((owner, name), oid) = row.map_err(Error::store)?;
                    if owner != repo {
                        break;
                    }
                    refs.insert(name, stored_oid(&oid)?);
                }
                Ok(refs)
            }

            fn objects(&self, repo: i64) -> Result<Vec<(Oid, Option<Oid>, u8)>> {
                let table = self.open(OBJECTS).map_err(Error::store)?;
                let mut objects = Vec::new();
                for row in table.range((repo, Vec::new())..) {
                    let ((owner, oid), row) = row.map_err(Error::store)?;
                    if owner != repo {
                        break;
                    }
                    let base = row.base.as_deref().map(stored_oid).transpose()?;
                    objects.push((stored_oid(&oid)?, base, row.depth));
                }
                Ok(objects)
            }

            fn object(&self, key: &ObjectKey) -> Result<Option<Ref<ObjectKey, ObjectRow>>> {
                self.open(OBJECTS).map_err(Error::store)?.get_ref(key).map_err(Error::store)
            }
        }
    )*};
}

source!(ReadTxn, WriteTxn);

fn remove_under<V: Value + ?Sized, P: tachyon_db::KeyPart + Default>(
    tx: &WriteTxn,
    table: TableDef<(i64, P), V>,
    repo: i64,
) -> Result<()> {
    let mut table = tx.open(table).map_err(Error::store)?;
    match repo.checked_add(1) {
        Some(next) => table.remove_range((repo, P::default())..(next, P::default())),
        None => table.remove_range((repo, P::default())..),
    }
    .map_err(Error::store)?;
    Ok(())
}

/// The objects outside `doomed` whose delta chain passes through one of `whole`, which now
/// ends it, and their depths, given each object's base and depth in `rows`.
fn shortened_chains(
    rows: &HashMap<Oid, (Option<Oid>, u8)>,
    doomed: &HashSet<Oid>,
    whole: &HashSet<Oid>,
) -> Vec<(Oid, u8)> {
    // `None` for objects whose chain passes through none of `whole`.
    let mut depths: HashMap<Oid, Option<u8>> = whole.iter().map(|oid| (*oid, Some(0))).collect();
    let mut shortened = Vec::new();
    for start in rows.keys().filter(|oid| !doomed.contains(oid)) {
        let mut chain = Vec::new();
        let mut at = *start;
        let mut depth = loop {
            if let Some(depth) = depths.get(&at) {
                break *depth;
            }
            match rows.get(&at) {
                Some((Some(base), _)) => {
                    chain.push(at);
                    at = *base;
                }
                _ => break None,
            }
        };
        for oid in chain.into_iter().rev() {
            depth = depth.map(|depth| depth.saturating_add(1));
            depths.insert(oid, depth);
            if let Some(depth) = depth {
                shortened.push((oid, depth));
            }
        }
    }
    shortened
}

fn view(entry: &Ref<ObjectKey, ObjectRow>) -> Result<ObjectView<'_>> {
    entry.value().map_err(Error::store)
}

fn row_kind(row: &ObjectView<'_>) -> Result<ObjectKind> {
    ObjectKind::from_code(row.kind()).ok_or(Error::Corrupt("stored object kind"))
}

fn row_base(row: &ObjectView<'_>) -> Result<Option<Oid>> {
    let base = row.base().map_err(Error::store)?;
    base.map(|base| stored_oid(base.map_err(Error::store)?.as_slice()))
        .transpose()
}

/// An object's zlib stream: in place from its row, or else from its `DATA` row.
fn row_data<'r>(
    source: &impl Source,
    key: &ObjectKey,
    row: &ObjectView<'r>,
) -> Result<Cow<'r, [u8]>> {
    match row.data().map_err(Error::store)? {
        Some(data) => Ok(Cow::Borrowed(data.map_err(Error::store)?.as_slice())),
        None => source
            .get(DATA, key)?
            .map(Cow::Owned)
            .ok_or(Error::Corrupt("missing object data")),
    }
}

fn stored_oid(bytes: &[u8]) -> Result<Oid> {
    Oid::from_bytes(bytes).ok_or(Error::Corrupt("stored object id"))
}

fn stored_len(size: u64) -> Result<usize> {
    if size > MAX_OBJECT {
        return Err(Error::Corrupt("stored object size"));
    }
    usize::try_from(size).map_err(|_| Error::Corrupt("stored object size"))
}

/// A read object's id. It skips collision detection: every way in hashes with it, so what is
/// left to catch is corruption, and forging a row would take a second preimage.
fn rehash(format: ObjectFormat, kind: ObjectKind, body: &[u8]) -> Result<Oid> {
    let mut state = Checksum::new(format);
    state.update(format!("{} {}\0", kind.name(), body.len()).as_bytes());
    state.update(body);
    state.finish()
}

fn len64(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

/// A CRC-32 of what a pack copies from a row.
fn checksum(kind: ObjectKind, base: Option<Oid>, len: usize, data: &[u8]) -> u32 {
    let mut digest = CRC32.digest();
    digest.update(&[kind.code()]);
    digest.update(base.as_ref().map_or(&[][..], Oid::as_bytes));
    digest.update(&len64(len).to_le_bytes());
    digest.update(data);
    digest.finalize()
}

/// The row of an object of `size` bytes stored as zlib stream `data`, which inflates to
/// `data_size` bytes of a delta on `base` or of the whole body, and its checksum. Data too
/// large to inline is left out, for `DATA`.
fn object_row(
    kind: ObjectKind,
    size: u64,
    data: &[u8],
    data_size: usize,
    base: Option<Oid>,
    depth: u8,
) -> (ObjectRow, u32) {
    let row = ObjectRow {
        kind: kind.code(),
        size,
        data_size: len64(data_size),
        base: base.map(|base| base.as_bytes().to_vec()),
        depth,
        data: (data.len() <= INLINE_DATA).then(|| data.to_vec()),
    };
    (row, checksum(kind, base, data_size, data))
}

/// An object rebuilt from its rows. Only objects handed out get hashed: a delta base checked
/// on its own would cost a hash nobody needs.
#[derive(Debug)]
struct Loaded {
    kind: ObjectKind,
    body: Vec<u8>,
    depth: u8,
    verified: AtomicBool,
}

/// Objects one snapshot or transaction rebuilt. Delta chains and history walks read the same
/// bases over and over; keeping them turns each chain rebuild into one delta.
#[derive(Debug, Default)]
struct Cache {
    bytes: usize,
    objects: HashMap<Oid, Arc<Loaded>>,
    order: VecDeque<Oid>,
}

impl Cache {
    fn insert(&mut self, oid: Oid, object: &Arc<Loaded>) {
        let size = object.body.len();
        if size > CACHE_BYTES / 4 || self.objects.contains_key(&oid) {
            return;
        }
        while self.bytes.saturating_add(size) > CACHE_BYTES
            && let Some(oldest) = self.order.pop_front()
        {
            if let Some(removed) = self.objects.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed.body.len());
            }
        }
        self.objects.insert(oid, Arc::clone(object));
        self.order.push_back(oid);
        self.bytes = self.bytes.saturating_add(size);
    }
}

/// One repository's reads, shared by both handle types.
#[derive(Debug)]
struct Repo {
    id: i64,
    generation: u64,
    format: ObjectFormat,
    cache: Mutex<Cache>,
}

impl Repo {
    fn new(store: &TachyonStore) -> Self {
        Self {
            id: store.repo,
            generation: store.generation,
            format: store.format,
            cache: Mutex::default(),
        }
    }

    /// Repository `id` as `source` holds it, or `None` if it doesn't.
    fn find(source: &impl Source, id: i64) -> Result<Option<Self>> {
        let Some(row) = source.get(REPOS, id)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            id,
            generation: source.get(GENERATIONS, id)?.unwrap_or(0),
            format: ObjectFormat::from_name(&row.format)
                .ok_or(Error::Corrupt("repository format"))?,
            cache: Mutex::default(),
        }))
    }

    fn key(&self, oid: Oid) -> ObjectKey {
        (self.id, oid.as_bytes().to_vec())
    }

    /// Fails unless `source` holds the repository the handle opened, not one created under its
    /// id since.
    fn check(&self, source: &impl Source) -> Result<()> {
        let exists = source.get(REPOS, self.id)?.is_some();
        if exists && source.get(GENERATIONS, self.id)?.unwrap_or(0) == self.generation {
            Ok(())
        } else {
            Err(Error::store("repository was removed"))
        }
    }

    fn head(&self, source: &impl Source) -> Result<Option<String>> {
        Ok(source.get(REPOS, self.id)?.map(|row| row.head))
    }

    fn info(&self, source: &impl Source, oid: Oid) -> Result<Option<Info>> {
        let Some(entry) = source.object(&self.key(oid))? else {
            return Ok(None);
        };
        let row = view(&entry)?;
        Ok(Some(Info {
            kind: row_kind(&row)?,
            size: row.size(),
        }))
    }

    fn read(&self, source: &impl Source, oid: Oid) -> Result<Option<Object>> {
        let Some(loaded) = self.load(source, oid, MAX_DELTA_DEPTH)? else {
            return Ok(None);
        };
        if !loaded.verified.load(Ordering::Relaxed) {
            if rehash(self.format, loaded.kind, &loaded.body)? != oid {
                return Err(Error::Corrupt("stored object"));
            }
            loaded.verified.store(true, Ordering::Relaxed);
        }
        let kind = loaded.kind;
        // The cache doesn't take large bodies, so those are moved out instead of copied.
        let body =
            Arc::try_unwrap(loaded).map_or_else(|cached| cached.body.clone(), |loaded| loaded.body);
        Ok(Some(Object { oid, kind, body }))
    }

    fn stored(&self, source: &impl Source, oid: Oid) -> Result<Option<Stored>> {
        let key = self.key(oid);
        let stored = {
            let Some(entry) = source.object(&key)? else {
                return Ok(None);
            };
            let row = view(&entry)?;
            Stored {
                kind: row_kind(&row)?,
                base: row_base(&row)?,
                len: stored_len(row.data_size())?,
                data: row_data(source, &key, &row)?.into_owned(),
            }
        };
        match source.get(CHECKSUMS, &key)? {
            Some(found)
                if found == checksum(stored.kind, stored.base, stored.len, &stored.data) =>
            {
                Ok(Some(stored))
            }
            Some(_) => Err(Error::Corrupt("stored object data")),
            None => self.read(source, oid).map(|_| Some(stored)),
        }
    }

    /// Stores `oid` whole, rebuilt from its delta chain, so its base can go.
    fn rewrite_whole(&self, tx: &WriteTxn, oid: Oid) -> Result<()> {
        let object = self.read(tx, oid)?.ok_or(Error::Missing(oid))?;
        let data = object::compress(&object.body);
        let size = len64(object.body.len());
        let (row, checksum) = object_row(object.kind, size, &data, object.body.len(), None, 0);
        let key = self.key(oid);
        let mut table = tx.open(DATA).map_err(Error::store)?;
        table.remove(&key).map_err(Error::store)?;
        if row.data.is_none() {
            table.insert(&key, data.as_slice()).map_err(Error::store)?;
        }
        let mut checksums = tx.open(CHECKSUMS).map_err(Error::store)?;
        checksums.insert(&key, checksum).map_err(Error::store)?;
        let mut objects = tx.open(OBJECTS).map_err(Error::store)?;
        objects.insert(&key, row).map_err(Error::store)?;
        Ok(())
    }

    fn commit(&self, source: &impl Source, oid: Oid) -> Result<Option<CommitNode>> {
        if let Some(row) = source.get(COMMITS, self.key(oid))? {
            return Ok(Some(CommitNode {
                tree: stored_oid(&row.tree)?,
                parents: row
                    .parents
                    .iter()
                    .map(|parent| stored_oid(parent))
                    .collect::<Result<_>>()?,
                time: row.time,
                generation: Some(row.generation),
            }));
        }
        let Some(object) = self.read(source, oid)? else {
            return Ok(None);
        };
        if object.kind != ObjectKind::Commit {
            return Err(Error::Corrupt("not a commit"));
        }
        CommitNode::parse(&object.body)
            .map(Some)
            .ok_or(Error::Corrupt("commit"))
    }

    /// The concatenated ids of the trees and blobs below `tree` that `parent` lacks at the same
    /// path, or `None` once the trees read pass `budget` bytes.
    fn introduced(
        &self,
        source: &impl Source,
        tree: Oid,
        parent: Option<Oid>,
        budget: &mut usize,
    ) -> Result<Option<Vec<u8>>> {
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        let mut stack = vec![(tree, parent)];
        while let Some((tree, parent)) = stack.pop() {
            if Some(tree) == parent || !seen.insert(tree) {
                continue;
            }
            found.extend_from_slice(tree.as_bytes());
            let Some(body) = self.tree_body(source, Some(tree), budget)? else {
                return Ok(None);
            };
            let Some(parent_body) = self.tree_body(source, parent, budget)? else {
                return Ok(None);
            };
            let parent_entries: HashMap<&[u8], (TreeMode, Oid)> =
                parse_tree(self.format, &parent_body)
                    .ok_or(Error::Corrupt("tree"))?
                    .into_iter()
                    .map(|entry| (entry.name, (entry.mode, entry.oid)))
                    .collect();
            for entry in parse_tree(self.format, &body).ok_or(Error::Corrupt("tree"))? {
                let before = parent_entries.get(entry.name).copied();
                // A gitlink's id is no object here, even when it names one.
                if before.is_some_and(|(mode, oid)| oid == entry.oid && mode != TreeMode::Gitlink) {
                    continue;
                }
                match entry.mode {
                    TreeMode::Tree => {
                        let before = before.filter(|(mode, _)| *mode == TreeMode::Tree);
                        stack.push((entry.oid, before.map(|(_, oid)| oid)));
                    }
                    TreeMode::Gitlink => {}
                    TreeMode::Regular | TreeMode::Executable | TreeMode::Symlink => {
                        if seen.insert(entry.oid) {
                            found.extend_from_slice(entry.oid.as_bytes());
                        }
                    }
                }
            }
        }
        Ok(Some(found))
    }

    /// Tree `oid`'s body, empty for `None`, or `None` if it passes what is left of `budget`.
    fn tree_body(
        &self,
        source: &impl Source,
        oid: Option<Oid>,
        budget: &mut usize,
    ) -> Result<Option<Vec<u8>>> {
        let Some(oid) = oid else {
            return Ok(Some(Vec::new()));
        };
        let object = self.read(source, oid)?.ok_or(Error::Missing(oid))?;
        if object.kind != ObjectKind::Tree {
            return Err(Error::Corrupt("not a tree"));
        }
        let Some(left) = budget.checked_sub(object.body.len()) else {
            return Ok(None);
        };
        *budget = left;
        Ok(Some(object.body))
    }

    fn introduced_ids(&self, source: &impl Source, oid: Oid) -> Result<Option<Vec<Oid>>> {
        let Some(ids) = source.get(INTRODUCED, self.key(oid))? else {
            return Ok(None);
        };
        let ids = ids.chunks_exact(self.format.oid_len());
        if !ids.remainder().is_empty() {
            return Err(Error::Corrupt("introduced ids"));
        }
        ids.map(stored_oid).collect::<Result<_>>().map(Some)
    }

    /// Rebuilds `oid` through at most `remaining` deltas, checking its chain but not its hash.
    fn load(&self, source: &impl Source, oid: Oid, remaining: u8) -> Result<Option<Arc<Loaded>>> {
        if let Some(cached) = self.cache().objects.get(&oid) {
            return Ok(Some(Arc::clone(cached)));
        }
        let key = self.key(oid);
        let Some(entry) = source.object(&key)? else {
            return Ok(None);
        };
        let row = view(&entry)?;
        let kind = row_kind(&row)?;
        let (size, data_size) = (stored_len(row.size())?, stored_len(row.data_size())?);
        // Inflated after the base, so a chain never holds every inflated delta at once.
        let data = || -> Result<Vec<u8>> {
            let data = row_data(source, &key, &row)?;
            object::decompress(&data, data_size).ok_or(Error::Corrupt("stored object data"))
        };
        let (body, depth) = match row_base(&row)? {
            Some(base) => {
                let remaining = remaining
                    .checked_sub(1)
                    .ok_or(Error::Corrupt("delta chain depth"))?;
                let base = self
                    .load(source, base, remaining)?
                    .ok_or(Error::Corrupt("missing delta base"))?;
                if base.kind != kind {
                    return Err(Error::Corrupt("delta changes the object kind"));
                }
                let body = delta::apply(&base.body, &data()?, size)
                    .filter(|body| body.len() == size)
                    .ok_or(Error::Corrupt("stored delta"))?;
                (
                    body,
                    base.depth
                        .checked_add(1)
                        .ok_or(Error::Corrupt("delta chain depth"))?,
                )
            }
            None if data_size == size => (data()?, 0),
            None => return Err(Error::Corrupt("stored object size")),
        };
        if depth != row.depth() {
            return Err(Error::Corrupt("delta chain depth"));
        }
        let loaded = Arc::new(Loaded {
            kind,
            body,
            depth,
            verified: AtomicBool::new(false),
        });
        self.cache().insert(oid, &loaded);
        Ok(Some(loaded))
    }

    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl BlockingStore for TachyonSnapshot {
    fn format(&self) -> ObjectFormat {
        self.repo.format
    }

    fn head(&self) -> Result<Option<String>> {
        self.repo.head(&self.rx)
    }

    fn refs(&self) -> Result<BTreeMap<String, Oid>> {
        self.rx.refs(self.repo.id)
    }

    fn info(&self, oid: Oid) -> Result<Option<Info>> {
        self.repo.info(&self.rx, oid)
    }

    fn read(&self, oid: Oid) -> Result<Option<Object>> {
        self.repo.read(&self.rx, oid)
    }

    fn stored(&self, oid: Oid) -> Result<Option<Stored>> {
        self.repo.stored(&self.rx, oid)
    }

    fn commit(&self, oid: Oid) -> Result<Option<CommitNode>> {
        self.repo.commit(&self.rx, oid)
    }

    fn introduced(&self, oid: Oid) -> Result<Option<Vec<Oid>>> {
        self.repo.introduced_ids(&self.rx, oid)
    }

    fn objects(&self) -> Result<Vec<Oid>> {
        let objects = self.rx.objects(self.repo.id)?;
        Ok(objects.into_iter().map(|(oid, ..)| oid).collect())
    }
}

impl BlockingStore for TachyonTransaction {
    fn format(&self) -> ObjectFormat {
        self.repo.format
    }

    fn head(&self) -> Result<Option<String>> {
        self.repo.head(&*self.tx())
    }

    fn refs(&self) -> Result<BTreeMap<String, Oid>> {
        self.tx().refs(self.repo.id)
    }

    fn info(&self, oid: Oid) -> Result<Option<Info>> {
        self.flush()?;
        self.repo.info(&*self.tx(), oid)
    }

    fn read(&self, oid: Oid) -> Result<Option<Object>> {
        self.flush()?;
        self.repo.read(&*self.tx(), oid)
    }

    fn stored(&self, oid: Oid) -> Result<Option<Stored>> {
        self.flush()?;
        self.repo.stored(&*self.tx(), oid)
    }

    fn commit(&self, oid: Oid) -> Result<Option<CommitNode>> {
        self.flush()?;
        self.repo.commit(&*self.tx(), oid)
    }

    fn introduced(&self, oid: Oid) -> Result<Option<Vec<Oid>>> {
        self.repo.introduced_ids(&*self.tx(), oid)
    }

    fn objects(&self) -> Result<Vec<Oid>> {
        self.flush()?;
        let objects = self.tx().objects(self.repo.id)?;
        Ok(objects.into_iter().map(|(oid, ..)| oid).collect())
    }
}

impl BlockingTransaction for TachyonTransaction {
    /// Keeps the pack's delta when its chain stays short and cheap to rebuild, and the
    /// object whole otherwise.
    fn insert(&mut self, entry: &Entry<'_>) -> Result<()> {
        let pending = self
            .pending
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        let tx = self.tx.get_mut().unwrap_or_else(PoisonError::into_inner);
        let existing = match pending.rows.get(&entry.oid) {
            Some((row, _)) => Some(row.kind),
            None => tx
                .object(&self.repo.key(entry.oid))?
                .map(|row| view(&row).map(|row| row.kind()))
                .transpose()?,
        };
        if let Some(kind) = existing {
            // Ids hash kind and body, and reads check both, so the row needs no rebuild.
            return if kind == entry.kind.code() {
                Ok(())
            } else {
                Err(Error::Corrupt("stored object kind"))
            };
        }
        let size = len64(entry.body.len());
        if size > MAX_OBJECT {
            return Err(Error::TooLarge("object"));
        }
        let base_row = match entry.base {
            Some((base, _)) => match pending.rows.get(&base) {
                Some((row, _)) => Some((row.depth, row.size)),
                None => match tx.object(&self.repo.key(base))? {
                    Some(base) => view(&base).map(|row| Some((row.depth(), row.size())))?,
                    None => None,
                },
            },
            None => None,
        };
        let delta = if let Some((base, delta_len)) = entry.base
            && let Some((base_depth, base_size)) = base_row
            && let Some(depth) = base_depth.checked_add(1)
            && depth <= MAX_DELTA_DEPTH
            && (size > MAX_DELTA_BASE
                || (len64(delta_len) <= MAX_DELTA_BASE && base_size <= MAX_DELTA_BASE))
        {
            Some((base, delta_len, depth))
        } else {
            None
        };
        let whole;
        let (data, data_size, base, depth) = match (delta, entry.base) {
            (Some((base, delta_len, depth)), _) => (entry.stored, delta_len, Some(base), depth),
            (None, None) => (entry.stored, entry.body.len(), None, 0),
            (None, Some(_)) => {
                whole = object::compress(entry.body);
                (whole.as_slice(), entry.body.len(), None, 0)
            }
        };
        let (row, checksum) = object_row(entry.kind, size, data, data_size, base, depth);
        if row.data.is_none() {
            pending.data.insert(entry.oid, data.to_vec());
        }
        pending.rows.insert(entry.oid, (row, checksum));
        pending.bytes = pending.bytes.saturating_add(data.len());
        if pending.bytes > PENDING_BYTES {
            self.flush()?;
        }
        if entry.kind == ObjectKind::Tree {
            self.tree_bytes = self.tree_bytes.saturating_add(entry.body.len());
            // Indexing reads it back; `Entry` ids are checked already.
            let loaded = Arc::new(Loaded {
                kind: entry.kind,
                body: entry.body.to_vec(),
                depth,
                verified: AtomicBool::new(true),
            });
            self.repo.cache().insert(entry.oid, &loaded);
        }
        if entry.kind == ObjectKind::Commit {
            let node = CommitNode::parse(entry.body).ok_or(Error::Corrupt("commit"))?;
            self.commits.insert(entry.oid, node);
        }
        Ok(())
    }

    fn update_refs(&mut self, updates: &[RefUpdate]) -> Result<bool> {
        RefUpdate::validate(updates)?;
        let tx = self.tx.get_mut().unwrap_or_else(PoisonError::into_inner);
        let mut refs = tx.open(REFS).map_err(Error::store)?;
        for update in updates {
            let current = refs
                .get((self.repo.id, update.name.clone()))
                .map_err(Error::store)?;
            if current.as_deref().map(stored_oid).transpose()? != update.old {
                return Ok(false);
            }
        }
        let repo = self.repo.id;
        RefUpdate::check_names(updates, |from| {
            refs.range((repo, from.to_owned())..)
                .map(|row| {
                    let ((owner, name), _) = row.map_err(Error::store)?;
                    Ok((owner == repo).then_some(name))
                })
                .map_while(Result::transpose)
        })?;
        for update in updates {
            let key = (self.repo.id, update.name.clone());
            match update.new {
                Some(new) => refs.insert(key, new.as_bytes()),
                None => refs.remove(key),
            }
            .map_err(Error::store)?;
        }
        Ok(true)
    }

    fn set_head(&mut self, target: &str) -> Result<()> {
        if !valid_ref_name(target) {
            return Err(Error::Invalid("HEAD target"));
        }
        let tx = self.tx.get_mut().unwrap_or_else(PoisonError::into_inner);
        let mut repos = tx.open(REPOS).map_err(Error::store)?;
        let mut row = repos
            .get(self.repo.id)
            .map_err(Error::store)?
            .ok_or_else(|| Error::store("repository was removed"))?;
        target.clone_into(&mut row.head);
        repos.insert(self.repo.id, row).map_err(Error::store)?;
        Ok(())
    }

    /// Objects left with a delta on a removed one are rewritten whole: kept as their base, it
    /// would stay without the objects it links to. Write transactions are serialized, so no
    /// other can make a removed object reachable.
    fn remove_objects(&mut self, oids: &[Oid]) -> Result<usize> {
        self.flush()?;
        let tx = self.tx.get_mut().unwrap_or_else(PoisonError::into_inner);
        let rows: HashMap<Oid, (Option<Oid>, u8)> = tx
            .objects(self.repo.id)?
            .into_iter()
            .map(|(oid, base, depth)| (oid, (base, depth)))
            .collect();
        let doomed: HashSet<Oid> = oids
            .iter()
            .copied()
            .filter(|oid| rows.contains_key(oid))
            .collect();
        let mut orphans: Vec<(u8, Oid)> = rows
            .iter()
            .filter(|(oid, (base, _))| {
                !doomed.contains(*oid) && base.is_some_and(|base| doomed.contains(&base))
            })
            .map(|(oid, (_, depth))| (*depth, *oid))
            .collect();
        // Deepest first: a chain holds only shallower objects, so no rebuild meets a rewrite.
        orphans.sort_unstable_by(|a, b| b.cmp(a));
        for (_, oid) in &orphans {
            self.repo.rewrite_whole(tx, *oid)?;
        }
        let whole: HashSet<Oid> = orphans.into_iter().map(|(_, oid)| oid).collect();
        let mut objects = tx.open(OBJECTS).map_err(Error::store)?;
        for (oid, depth) in shortened_chains(&rows, &doomed, &whole) {
            let key = self.repo.key(oid);
            let mut row = objects
                .get(&key)
                .map_err(Error::store)?
                .ok_or(Error::Missing(oid))?;
            row.depth = depth;
            objects.insert(&key, row).map_err(Error::store)?;
        }
        let mut data = tx.open(DATA).map_err(Error::store)?;
        let mut checksums = tx.open(CHECKSUMS).map_err(Error::store)?;
        let mut commits = tx.open(COMMITS).map_err(Error::store)?;
        let mut introduced = tx.open(INTRODUCED).map_err(Error::store)?;
        for oid in &doomed {
            let key = self.repo.key(*oid);
            objects.remove(&key).map_err(Error::store)?;
            data.remove(&key).map_err(Error::store)?;
            checksums.remove(&key).map_err(Error::store)?;
            commits.remove(&key).map_err(Error::store)?;
            introduced.remove(&key).map_err(Error::store)?;
        }
        self.commits.retain(|oid, _| !doomed.contains(oid));
        *self.repo.cache() = Cache::default();
        Ok(doomed.len())
    }

    fn finish(self) -> Result<()> {
        self.into_inner()?.commit().map_err(Error::store)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{block_on, write_object};

    #[test]
    fn packs_never_copy_a_damaged_row() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = Db::in_memory(tachyon_db::Options::default())?;
        let (tx, repo) = (db.begin_write()?, rand::random());
        TachyonStore::create(&tx, repo, ObjectFormat::Sha256)?;
        tx.commit()?;
        let store = TachyonStore::open(&db, repo)?.ok_or("repository missing")?;
        let mut body = vec![0; 4096];
        rand::fill(body.as_mut_slice());
        let mut txn = store.begin()?;
        let blob = block_on(write_object(&mut txn, ObjectKind::Blob, &body))?;
        block_on(super::super::Transaction::finish(txn))?;

        let key = (repo, blob.as_bytes().to_vec());
        let tx = db.begin_write()?;
        let mut data = tx.open(DATA)?.get(&key)?.ok_or("data missing")?;
        let byte = data
            .get_mut(rand::random_range(0..4096usize))
            .ok_or("data too short")?;
        *byte ^= 1 << rand::random_range(0..8);
        tx.open(DATA)?.insert(&key, data.as_slice())?;
        tx.commit()?;
        let stored = || BlockingStore::stored(&store.snapshot()?, blob);
        assert!(matches!(stored(), Err(Error::Corrupt(_))));
        // Rows from before checksums are rebuilt and hashed instead.
        db.write(|tx| tx.open(CHECKSUMS)?.remove(&key))?;
        assert!(matches!(stored(), Err(Error::Corrupt(_))));
        Ok(())
    }
}
