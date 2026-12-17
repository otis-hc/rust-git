use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;
use std::sync::{Arc, PoisonError, RwLock};

use super::{BlockingStore, BlockingTransaction, Info};
use crate::object::{Object, ObjectKind};
use crate::pack::Entry;
use crate::refs::{RefUpdate, valid_ref_name};
use crate::{Error, ObjectFormat, Oid, Result};

type Objects = HashMap<Oid, (ObjectKind, Arc<[u8]>)>;

#[derive(Debug, Default)]
struct Repo {
    head: Option<String>,
    refs: BTreeMap<String, Oid>,
    objects: Objects,
    versions: Versions,
}

/// How many finished transactions changed each part of a repository.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Versions {
    refs: u64,
    inserts: u64,
    removals: u64,
}

/// A repository held in memory, for tests and short-lived clones. Clones share it.
///
/// ```
/// use rust_git::store::{MemoryStore, Store, block_on, write_object};
/// use rust_git::object::ObjectKind;
/// use rust_git::ObjectFormat;
///
/// let store = MemoryStore::new(ObjectFormat::Sha256);
/// let mut txn = store.begin();
/// let blob = block_on(write_object(&mut txn, ObjectKind::Blob, b"hi\n"))?;
/// block_on(rust_git::store::Transaction::finish(txn))?;
/// assert_eq!(block_on(store.read(blob))?.unwrap().body, b"hi\n");
/// # Ok::<_, rust_git::Error>(())
/// ```
#[derive(Clone, Debug)]
pub struct MemoryStore {
    format: ObjectFormat,
    repo: Arc<RwLock<Repo>>,
}

/// A change to a [`MemoryStore`]. [`finish`](BlockingTransaction::finish) fails if another
/// that finished since this one began removed objects, or changed refs while this one did
/// too, or changed anything while this one removed objects.
#[derive(Debug)]
pub struct MemoryTransaction {
    store: MemoryStore,
    versions: Versions,
    head: Option<String>,
    refs: BTreeMap<String, Oid>,
    refs_changed: bool,
    objects: Objects,
    removed: HashSet<Oid>,
}

impl MemoryStore {
    /// An empty repository whose `HEAD` points at `refs/heads/main`.
    #[must_use]
    pub fn new(format: ObjectFormat) -> Self {
        let repo = Repo {
            head: Some("refs/heads/main".to_owned()),
            ..Repo::default()
        };
        Self {
            format,
            repo: Arc::new(RwLock::new(repo)),
        }
    }

    /// Starts a transaction.
    #[must_use]
    pub fn begin(&self) -> MemoryTransaction {
        let repo = self.repo.read().unwrap_or_else(PoisonError::into_inner);
        MemoryTransaction {
            store: self.clone(),
            versions: repo.versions,
            head: repo.head.clone(),
            refs: repo.refs.clone(),
            refs_changed: false,
            objects: HashMap::new(),
            removed: HashSet::new(),
        }
    }

    fn object(&self, oid: Oid) -> Option<(ObjectKind, Arc<[u8]>)> {
        let repo = self.repo.read().unwrap_or_else(PoisonError::into_inner);
        repo.objects.get(&oid).cloned()
    }
}

fn object(oid: Oid, (kind, body): (ObjectKind, Arc<[u8]>)) -> Object {
    Object {
        oid,
        kind,
        body: body.to_vec(),
    }
}

fn info((kind, body): &(ObjectKind, Arc<[u8]>)) -> Info {
    Info {
        kind: *kind,
        size: u64::try_from(body.len()).unwrap_or(u64::MAX),
    }
}

impl BlockingStore for MemoryStore {
    fn format(&self) -> ObjectFormat {
        self.format
    }

    fn head(&self) -> Result<Option<String>> {
        let repo = self.repo.read().unwrap_or_else(PoisonError::into_inner);
        Ok(repo.head.clone())
    }

    fn refs(&self) -> Result<BTreeMap<String, Oid>> {
        let repo = self.repo.read().unwrap_or_else(PoisonError::into_inner);
        Ok(repo.refs.clone())
    }

    fn info(&self, oid: Oid) -> Result<Option<Info>> {
        Ok(self.object(oid).as_ref().map(info))
    }

    fn read(&self, oid: Oid) -> Result<Option<Object>> {
        Ok(self.object(oid).map(|found| object(oid, found)))
    }

    fn objects(&self) -> Result<Vec<Oid>> {
        let repo = self.repo.read().unwrap_or_else(PoisonError::into_inner);
        Ok(repo.objects.keys().copied().collect())
    }
}

impl MemoryTransaction {
    fn object(&self, oid: Oid) -> Option<(ObjectKind, Arc<[u8]>)> {
        if self.removed.contains(&oid) {
            return None;
        }
        self.objects
            .get(&oid)
            .cloned()
            .or_else(|| self.store.object(oid))
    }
}

impl BlockingStore for MemoryTransaction {
    fn format(&self) -> ObjectFormat {
        self.store.format
    }

    fn head(&self) -> Result<Option<String>> {
        Ok(self.head.clone())
    }

    fn refs(&self) -> Result<BTreeMap<String, Oid>> {
        Ok(self.refs.clone())
    }

    fn info(&self, oid: Oid) -> Result<Option<Info>> {
        Ok(self.object(oid).as_ref().map(info))
    }

    fn read(&self, oid: Oid) -> Result<Option<Object>> {
        Ok(self.object(oid).map(|found| object(oid, found)))
    }

    fn objects(&self) -> Result<Vec<Oid>> {
        let mut oids = BlockingStore::objects(&self.store)?;
        oids.extend(self.objects.keys().copied());
        oids.sort_unstable();
        oids.dedup();
        oids.retain(|oid| !self.removed.contains(oid));
        Ok(oids)
    }
}

impl BlockingTransaction for MemoryTransaction {
    fn insert(&mut self, entry: &Entry<'_>) -> Result<()> {
        self.removed.remove(&entry.oid);
        self.objects
            .entry(entry.oid)
            .or_insert_with(|| (entry.kind, Arc::from(entry.body)));
        Ok(())
    }

    fn update_refs(&mut self, updates: &[RefUpdate]) -> Result<bool> {
        RefUpdate::validate(updates)?;
        if updates
            .iter()
            .any(|update| self.refs.get(&update.name).copied() != update.old)
        {
            return Ok(false);
        }
        RefUpdate::check_names(updates, |from| {
            let from = (Bound::Included(from.to_owned()), Bound::Unbounded);
            self.refs
                .range::<String, _>(from)
                .map(|(name, _)| Ok(name.clone()))
        })?;
        for update in updates {
            match update.new {
                Some(new) => self.refs.insert(update.name.clone(), new),
                None => self.refs.remove(&update.name),
            };
        }
        self.refs_changed = true;
        Ok(true)
    }

    fn set_head(&mut self, target: &str) -> Result<()> {
        if !valid_ref_name(target) {
            return Err(Error::Invalid("HEAD target"));
        }
        self.head = Some(target.to_owned());
        self.refs_changed = true;
        Ok(())
    }

    fn remove_objects(&mut self, oids: &[Oid]) -> Result<usize> {
        let mut removed = 0usize;
        for oid in oids {
            if self.object(*oid).is_some() {
                self.objects.remove(oid);
                self.removed.insert(*oid);
                removed = removed.saturating_add(1);
            }
        }
        Ok(removed)
    }

    fn finish(self) -> Result<()> {
        let mut repo = self
            .store
            .repo
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        // Objects added or refs moved meanwhile may link to the objects removed, and the
        // reverse; refs moved meanwhile would be overwritten.
        let (now, then) = (repo.versions, self.versions);
        let inserted = !self.objects.is_empty();
        let removed = !self.removed.is_empty();
        if (removed && now != then)
            || ((inserted || self.refs_changed) && now.removals != then.removals)
            || (self.refs_changed && now.refs != then.refs)
        {
            return Err(Error::store("conflicting change during the transaction"));
        }
        if self.refs_changed {
            repo.versions.refs = now.refs.wrapping_add(1);
            repo.refs = self.refs;
            repo.head = self.head;
        }
        if removed {
            repo.versions.removals = now.removals.wrapping_add(1);
            for oid in &self.removed {
                repo.objects.remove(oid);
            }
        }
        if inserted {
            repo.versions.inserts = now.inserts.wrapping_add(1);
            repo.objects.extend(self.objects);
        }
        drop(repo);
        Ok(())
    }
}
