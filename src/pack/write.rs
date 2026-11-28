use std::collections::{HashMap, HashSet};

use super::{
    Shallow, write_entry_header, write_header, write_ofs_delta_header, write_ref_delta_header,
};
use crate::crypto::Checksum;
use crate::object::{self, Object, ObjectKind, Tag, TreeMode, parse_tree};
use crate::store::{Store, Stored};
use crate::walk::History;
use crate::{Error, ObjectFormat, Oid, Result, pkt_line};

/// How much pack data [`PackStream::next`] gathers before returning it.
const CHUNK: usize = 64 * 1024;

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
}

impl Default for PackOptions {
    fn default() -> Self {
        Self {
            thin: false,
            ofs_delta: true,
            sideband: false,
            limit: crate::Limits::default().objects,
        }
    }
}

/// A pack of everything reachable from some tips but not from what the receiver has, produced
/// a chunk at a time so it never sits whole in memory.
///
/// Objects the store keeps packed are copied without recompressing; a delta whose base the
/// receiver won't have is rebuilt and sent whole.
#[derive(Debug)]
pub struct PackStream<'s, S> {
    store: &'s S,
    options: PackOptions,
    objects: Vec<Oid>,
    position: usize,
    listed: HashSet<Oid>,
    receiver_has: HashSet<Oid>,
    offsets: HashMap<Oid, u64>,
    written: u64,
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
        let mut objects = Vec::new();
        let mut listed = HashSet::new();
        let (mut want_commits, mut want_trees) = (Vec::new(), Vec::new());
        for want in wants {
            let mut oid = *want;
            loop {
                match store.info(oid).await?.map(|info| info.kind) {
                    Some(ObjectKind::Commit) => break want_commits.push(oid),
                    Some(ObjectKind::Tree) => break want_trees.push(oid),
                    Some(kind @ (ObjectKind::Tag | ObjectKind::Blob)) => {
                        if !listed.insert(oid) {
                            break;
                        }
                        objects.push(oid);
                        if kind == ObjectKind::Blob {
                            break;
                        }
                        let tag = store.read(oid).await?.ok_or(Error::Missing(oid))?;
                        oid = Tag::parse(&tag.body).ok_or(Error::Corrupt("tag"))?.object;
                    }
                    None => return Err(Error::Missing(oid)),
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
        let cut: HashSet<Oid> = shallow.boundary.iter().copied().collect();
        // A sent commit's first parent is sent too or bounds what the receiver has, so its
        // introduced objects add up to its whole tree; unless history is cut below it.
        let mut introduced = HashSet::new();
        for (oid, mark) in &history.marks {
            if mark.has {
                receiver_has.insert(*oid);
                continue;
            }
            if listed.insert(*oid) {
                objects.push(*oid);
            }
            match store.introduced(*oid).await? {
                Some(oids) if !cut.contains(oid) => introduced.extend(oids),
                _ => want_trees.push(mark.node.tree),
            }
        }
        if objects.len() > limit {
            return Err(Error::TooLarge("pack object count"));
        }
        // Only the trees of had commits bordering what is sent need listing, for thin-pack
        // bases and to leave out what the receiver holds.
        let boundary: HashSet<Oid> = history.boundary().map(|(_, node)| node.tree).collect();
        for tree in boundary {
            list_tree(store, tree, &HashSet::new(), &mut receiver_has, limit).await?;
        }
        for tree in want_trees {
            objects.extend(list_tree(store, tree, &receiver_has, &mut listed, limit).await?);
            if objects.len() > limit {
                return Err(Error::TooLarge("pack object count"));
            }
        }
        // Last, as `list_tree` takes a listed tree to have everything below it listed too.
        for oid in introduced {
            if !receiver_has.contains(&oid) && listed.insert(oid) {
                objects.push(oid);
            }
        }
        if objects.len() > limit {
            return Err(Error::TooLarge("pack object count"));
        }
        // Id order reads neighbouring keys together in most backends; reference deltas let a
        // pack hold its objects in any order.
        objects.sort_unstable();
        Ok(Self {
            store,
            options,
            objects,
            position: 0,
            listed,
            receiver_has,
            offsets: HashMap::new(),
            written: 0,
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
        if self.written == 0 {
            write_header(self.objects.len(), &mut pack)?;
        }
        while pack.len() < CHUNK
            && let Some(oid) = self.objects.get(self.position).copied()
        {
            self.position = self.position.saturating_add(1);
            let start = self.written.saturating_add(len64(pack.len()));
            self.write_object(oid, start, &mut pack).await?;
            self.offsets.insert(oid, start);
        }
        checksum.update(&pack);
        self.written = self.written.saturating_add(len64(pack.len()));
        let done = self.position >= self.objects.len();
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

    async fn write_object(&self, oid: Oid, start: u64, pack: &mut Vec<u8>) -> Result<()> {
        match self.store.stored(oid).await? {
            Some(Stored {
                base: Some(base),
                len,
                data,
                ..
            }) if self.options.ofs_delta && self.offsets.contains_key(&base) => {
                let base_start = self.offsets.get(&base).copied().unwrap_or_default();
                write_ofs_delta_header(len, start.saturating_sub(base_start), pack);
                pack.extend_from_slice(&data);
            }
            Some(Stored {
                base: Some(base),
                len,
                data,
                ..
            }) if self.listed.contains(&base)
                || (self.options.thin && self.receiver_has.contains(&base)) =>
            {
                write_ref_delta_header(len, base, pack);
                pack.extend_from_slice(&data);
            }
            Some(Stored {
                kind,
                base: None,
                len,
                data,
            }) => {
                write_entry_header(kind, len, pack);
                pack.extend_from_slice(&data);
            }
            _ => {
                let object = self.store.read(oid).await?.ok_or(Error::Missing(oid))?;
                write_entry_header(object.kind, object.body.len(), pack);
                pack.extend_from_slice(&object::compress(&object.body));
            }
        }
        Ok(())
    }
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
async fn list_tree<S: Store + Sync>(
    store: &S,
    root: Oid,
    skip: &HashSet<Oid>,
    seen: &mut HashSet<Oid>,
    limit: usize,
) -> Result<Vec<Oid>> {
    let mut found = Vec::new();
    let mut stack = vec![root];
    while let Some(tree) = stack.pop() {
        if skip.contains(&tree) || !seen.insert(tree) {
            continue;
        }
        found.push(tree);
        let body = read(store, tree, ObjectKind::Tree).await?;
        for entry in parse_tree(store.format(), &body).ok_or(Error::Corrupt("tree"))? {
            match entry.mode {
                TreeMode::Tree => stack.push(entry.oid),
                TreeMode::Gitlink => {}
                TreeMode::Regular | TreeMode::Executable | TreeMode::Symlink => {
                    if !skip.contains(&entry.oid) && seen.insert(entry.oid) {
                        found.push(entry.oid);
                    }
                }
            }
        }
        if found.len() > limit {
            return Err(Error::TooLarge("pack object count"));
        }
    }
    Ok(found)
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
