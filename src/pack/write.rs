use std::collections::{HashMap, HashSet, VecDeque};

use super::{
    Shallow, write_entry_header, write_header, write_ofs_delta_header, write_ref_delta_header,
};
use crate::crypto::Checksum;
use crate::object::{self, Entries, Object, ObjectKind, RawTag, TreeMode};
use crate::store::{Store, Stored};
use crate::walk::{self, History};
use crate::{Error, ObjectFormat, Oid, Result, pkt_line};

/// Most pack data [`PackStream::next`] returns at once, before framing and the checksum: what
/// one side-band packet carries.
const CHUNK: usize = pkt_line::MAX_DATA - 1;

/// How a [`PackStream`] writes its pack.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PackOptions {
    /// Deltas may use bases the receiver has but the pack lacks (`thin-pack`).
    pub thin: bool,
    /// Deltas may name their base by offset (`ofs-delta`).
    pub ofs_delta: bool,
    /// Frame the pack as side-band-64k band 1 packets ending in a flush, as fetch responses
    /// with `side-band-64k` do.
    pub sideband: bool,
    /// Most objects the pack may hold.
    pub limit: usize,
    /// Which annotated tags the pack holds besides those wanted.
    pub tags: Tags,
}

/// Which annotated tags a [`PackStream`] holds besides those wanted and those they name.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Tags {
    /// No others.
    #[default]
    Wanted,
    /// Also those under `refs/tags/` that peel to an object the pack holds (`include-tag`).
    Included,
}

impl Default for PackOptions {
    fn default() -> Self {
        Self {
            thin: false,
            ofs_delta: true,
            sideband: false,
            limit: crate::Limits::default().objects,
            tags: Tags::Wanted,
        }
    }
}

/// A pack of everything reachable from some tips but not from what the receiver has, produced
/// a chunk at a time so it never sits whole in memory.
///
/// Besides the chunk, it holds the one object it is writing, about 41 bytes per object of the
/// pack and, for a thin pack, the ids of what the receiver has.
///
/// Objects the store keeps packed are copied without recompressing; a delta whose base the
/// receiver won't have is rebuilt and sent whole.
#[derive(Debug)]
pub struct PackStream<'s, S> {
    store: &'s S,
    options: PackOptions,
    /// What the pack holds, sorted.
    objects: Vec<Oid>,
    /// Where each object written so far starts, in the order of `objects`.
    offsets: Vec<u64>,
    /// What a thin pack's deltas may use as bases besides `objects`.
    receiver_has: HashSet<Oid>,
    /// Bytes not yet returned: the header, then each object's entry header and data.
    queued: VecDeque<Vec<u8>>,
    /// How much of the front of `queued` was returned.
    taken: usize,
    /// Where the next object starts.
    end: u64,
    checksum: Option<Checksum>,
}

impl<'s, S: Store + Sync> PackStream<'s, S> {
    /// Plans a pack of what `wants` reach that `haves` don't. Tags among `wants` are sent and
    /// peeled; `haves` the store lacks are ignored. History is walked newest first and only
    /// until what the receiver has is told apart from what it lacks, and stops at `shallow`'s
    /// cuts.
    ///
    /// # Errors
    ///
    /// [`Error::Missing`] for a missing want or a hole in history below one,
    /// [`Error::TooLarge`] past `options.limit` objects, and backend failures.
    pub async fn new(
        store: &'s S,
        wants: &[Oid],
        haves: &[Oid],
        shallow: &Shallow,
        options: PackOptions,
    ) -> Result<Self> {
        let limit = options.limit;
        let (tags, ends) = walk::peel_all(store, wants, limit).await?;
        let mut listed: HashSet<Oid> = tags.into_iter().collect();
        let (mut want_commits, mut want_trees) = (Vec::new(), Vec::new());
        for (oid, kind) in ends {
            match kind {
                ObjectKind::Commit => want_commits.push(oid),
                ObjectKind::Tree => want_trees.push(oid),
                ObjectKind::Blob | ObjectKind::Tag => {
                    listed.insert(oid);
                }
            }
        }

        let mut receiver_has = HashSet::new();
        let mut have_commits = Vec::new();
        // The receiver has its shallow commits, just not their parents.
        for have in haves.iter().chain(&shallow.receiver) {
            match store.info(*have).await?.map(|info| info.kind) {
                Some(ObjectKind::Commit) => have_commits.push(*have),
                // The receiver holds everything below any object it has.
                Some(_) => {
                    receiver_has.insert(*have);
                }
                None => {}
            }
        }
        let history =
            History::walk(store, &want_commits, &have_commits, shallow, limit, false).await?;
        let mut lacking = Vec::new();
        for (oid, mark) in &history.marks {
            if mark.has {
                receiver_has.insert(*oid);
            } else {
                lacking.push((*oid, mark.node.tree));
                listed.insert(*oid);
            }
        }
        if listed.len() > limit {
            return Err(Error::TooLarge("pack object count"));
        }
        // Only the trees of had commits bordering what is sent need listing, for thin-pack
        // bases and to leave out what the receiver holds.
        let boundary: HashSet<Oid> = history.boundary().map(|(_, node)| node.tree).collect();
        drop(history);
        for tree in boundary {
            list_tree(store, tree, &HashSet::new(), &mut receiver_has, limit).await?;
        }
        // A sent commit's first parent is sent too or bounds what the receiver has, so its
        // introduced objects add up to its whole tree; unless history is cut below it. All of
        // those the receiver lacks are sent, so they count against the limit as they come.
        let cut: HashSet<Oid> = shallow.boundary.iter().copied().collect();
        let mut introduced = HashSet::new();
        for (oid, tree) in lacking {
            match store.introduced(oid).await? {
                Some(oids) if !cut.contains(&oid) => {
                    introduced.extend(oids.into_iter().filter(|oid| !receiver_has.contains(oid)));
                    if introduced.len() > limit {
                        return Err(Error::TooLarge("pack object count"));
                    }
                }
                _ => want_trees.push(tree),
            }
        }
        for tree in want_trees {
            list_tree(store, tree, &receiver_has, &mut listed, limit).await?;
            if listed.len() > limit {
                return Err(Error::TooLarge("pack object count"));
            }
        }
        // Last, as `list_tree` takes a listed tree to have everything below it listed too.
        listed.extend(introduced);
        if options.tags == Tags::Included {
            let tags = tags_onto(store, &listed, &receiver_has, limit).await?;
            listed.extend(tags);
        }
        if listed.len() > limit {
            return Err(Error::TooLarge("pack object count"));
        }
        if !options.thin {
            receiver_has = HashSet::new();
        }
        let mut objects: Vec<Oid> = listed.into_iter().collect();
        // Id order reads neighbouring keys together in most backends; reference deltas let a
        // pack hold its objects in any order.
        objects.sort_unstable();
        let mut header = Vec::new();
        write_header(objects.len(), &mut header)?;
        Ok(Self {
            store,
            options,
            offsets: Vec::with_capacity(objects.len()),
            objects,
            receiver_has,
            end: len64(header.len()),
            queued: VecDeque::from([header]),
            taken: 0,
            checksum: Some(Checksum::new(store.format())),
        })
    }

    /// How many objects the pack holds.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.objects.len()
    }

    /// Whether the pack holds no objects; it still has a header and checksum.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// The next chunk of the pack, or `None` once it has all been returned.
    ///
    /// # Errors
    ///
    /// [`Error::Missing`] for an object that vanished since planning, and backend failures.
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        let Some(mut checksum) = self.checksum.take() else {
            return Ok(None);
        };
        let mut pack = Vec::with_capacity(CHUNK);
        loop {
            while let Some(front) = self.queued.front() {
                let rest = front.get(self.taken..).unwrap_or_default();
                let room = CHUNK.saturating_sub(pack.len());
                let take = rest.get(..room).unwrap_or(rest);
                pack.extend_from_slice(take);
                if take.len() < rest.len() {
                    self.taken = self.taken.saturating_add(take.len());
                    break;
                }
                self.queued.pop_front();
                self.taken = 0;
            }
            if pack.len() >= CHUNK {
                break;
            }
            let Some(oid) = self.objects.get(self.offsets.len()).copied() else {
                break;
            };
            self.queue_object(oid).await?;
        }
        checksum.update(&pack);
        let done = self.queued.is_empty() && self.offsets.len() >= self.objects.len();
        if done {
            pack.extend_from_slice(checksum.finish()?.as_bytes());
        } else {
            self.checksum = Some(checksum);
        }
        if !self.options.sideband {
            return Ok(Some(pack));
        }
        let mut framed = Vec::with_capacity(pack.len().saturating_add(16));
        pkt_line::encode_band(1, &pack, &mut framed);
        if done {
            pkt_line::flush(&mut framed);
        }
        Ok(Some(framed))
    }

    /// Queues object `oid`'s entry.
    async fn queue_object(&mut self, oid: Oid) -> Result<()> {
        let start = self.end;
        let mut header = Vec::new();
        let stored = self.store.stored(oid).await?;
        let base = stored.as_ref().and_then(|stored| stored.base);
        let listed = base.and_then(|base| self.objects.binary_search(&base).ok());
        let base_start = listed.and_then(|at| self.offsets.get(at).copied());
        let data = match (stored, base_start) {
            (
                Some(Stored {
                    base: Some(_),
                    len,
                    data,
                    ..
                }),
                Some(base_start),
            ) if self.options.ofs_delta => {
                write_ofs_delta_header(len, start.saturating_sub(base_start), &mut header);
                data
            }
            (
                Some(Stored {
                    base: Some(base),
                    len,
                    data,
                    ..
                }),
                _,
            ) if listed.is_some() || (self.options.thin && self.receiver_has.contains(&base)) => {
                write_ref_delta_header(len, base, &mut header);
                data
            }
            (
                Some(Stored {
                    kind,
                    base: None,
                    len,
                    data,
                }),
                _,
            ) => {
                write_entry_header(kind, len, &mut header);
                data
            }
            _ => {
                let object = self.store.read(oid).await?.ok_or(Error::Missing(oid))?;
                write_entry_header(object.kind, object.body.len(), &mut header);
                object::compress(&object.body)
            }
        };
        let len = len64(header.len()).saturating_add(len64(data.len()));
        self.end = self.end.saturating_add(len);
        self.offsets.push(start);
        self.queued.extend([header, data]);
        Ok(())
    }
}

/// The annotated tags under `refs/tags/`, and those they name in turn, that peel to an object
/// of `listed`, as `git pack-objects --include-tag` adds them. Chains share the tags they read,
/// which count against `limit`.
///
/// # Errors
///
/// [`Error::TooLarge`] past `limit` tags, [`Error::Corrupt`] for a broken tag, and backend
/// failures.
async fn tags_onto<S: Store + Sync>(
    store: &S,
    listed: &HashSet<Oid>,
    receiver_has: &HashSet<Oid>,
    limit: usize,
) -> Result<Vec<Oid>> {
    // Each tag read, with the object its chain ends at, or `None` if one on the way is missing.
    let mut ends: HashMap<Oid, Option<Oid>> = HashMap::new();
    let mut found = Vec::new();
    for (name, start) in store.refs().await? {
        if !name.starts_with("refs/tags/")
            || listed.contains(&start)
            || receiver_has.contains(&start)
        {
            continue;
        }
        let mut chain = Vec::new();
        let mut oid = start;
        let end = loop {
            if let Some(end) = ends.get(&oid) {
                break *end;
            }
            match store.info(oid).await? {
                // One too large to peel stands for itself, as advertisements leave it unpeeled.
                Some(info) if info.kind == ObjectKind::Tag && info.size <= walk::MAX_PEELED_TAG => {
                    if ends.len().saturating_add(chain.len()) >= limit {
                        return Err(Error::TooLarge("tag chain"));
                    }
                    chain.push(oid);
                    let body = read(store, oid, ObjectKind::Tag).await?;
                    oid = RawTag::parse(&body).ok_or(Error::Corrupt("tag"))?.object;
                }
                Some(_) => break Some(oid),
                None => break None,
            }
        };
        if end.is_some_and(|end| listed.contains(&end)) {
            found.extend_from_slice(&chain);
        }
        ends.extend(chain.into_iter().map(|tag| (tag, end)));
    }
    Ok(found)
}

fn len64(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

async fn read<S: Store + Sync>(store: &S, oid: Oid, kind: ObjectKind) -> Result<Vec<u8>> {
    let object = store.read(oid).await?.ok_or(Error::Missing(oid))?;
    if object.kind != kind {
        return Err(Error::Corrupt("object of the wrong kind"));
    }
    Ok(object.body)
}

/// The trees and blobs below `root` in neither `skip` nor `seen`, which gains them. Blobs are
/// named by their tree entries and never read.
///
/// # Errors
///
/// [`Error::TooLarge`] once it finds more than `limit`, [`Error::Corrupt`] for a broken tree,
/// and backend failures.
async fn list_tree<S: Store + Sync>(
    store: &S,
    root: Oid,
    skip: &HashSet<Oid>,
    seen: &mut HashSet<Oid>,
    limit: usize,
) -> Result<()> {
    let before = seen.len();
    let mut stack = vec![root];
    while let Some(tree) = stack.pop() {
        if skip.contains(&tree) || !seen.insert(tree) {
            continue;
        }
        let body = read(store, tree, ObjectKind::Tree).await?;
        for entry in Entries::new(store.format(), &body) {
            let entry = entry.ok_or(Error::Corrupt("tree"))?;
            match entry.mode {
                TreeMode::Tree => stack.push(entry.oid),
                TreeMode::Gitlink => {}
                TreeMode::Regular | TreeMode::Executable | TreeMode::Symlink => {
                    if !skip.contains(&entry.oid) {
                        seen.insert(entry.oid);
                    }
                }
            }
        }
        if seen.len().saturating_sub(before) > limit {
            return Err(Error::TooLarge("pack object count"));
        }
    }
    Ok(())
}

/// A pack of `objects`, whole and in order.
///
/// # Errors
///
/// [`Error::TooLarge`] past `u32::MAX` objects.
pub fn encode(format: ObjectFormat, objects: &[Object]) -> Result<Vec<u8>> {
    let mut pack = Vec::new();
    write_header(objects.len(), &mut pack)?;
    for object in objects {
        write_entry_header(object.kind, object.body.len(), &mut pack);
        pack.extend_from_slice(&object::compress(&object.body));
    }
    let mut checksum = Checksum::new(format);
    checksum.update(&pack);
    pack.extend_from_slice(checksum.finish()?.as_bytes());
    Ok(pack)
}
