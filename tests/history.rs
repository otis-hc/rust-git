//! History walks and pack planning over merges and mixed haves.

#[cfg(feature = "tachyon-db")]
use std::collections::BTreeMap;
use std::collections::HashSet;

#[cfg(feature = "tachyon-db")]
use rust_git::object;
use rust_git::object::{Commit, Identity, ObjectKind, Tag, TreeEntry, TreeMode, encode_tree};
use rust_git::pack::{PackDecoder, PackOptions, PackStream, Shallow, Step, Tags};
use rust_git::refs::RefUpdate;
#[cfg(feature = "tachyon-db")]
use rust_git::store::TachyonStore;
use rust_git::store::{MemoryStore, Store, Transaction, block_on, write_object};
use rust_git::{Error, Limits, ObjectFormat, Oid, Result, gc, walk};

const FORMAT: ObjectFormat = ObjectFormat::Sha256;

fn blob<T: Transaction + Send>(txn: &mut T) -> Result<Oid> {
    let body = rand::random::<u128>().to_string();
    block_on(write_object(txn, ObjectKind::Blob, body.as_bytes()))
}

/// Writes a commit of `files` on `parents`; returns it and its tree.
fn commit<T: Transaction + Send>(
    txn: &mut T,
    parents: Vec<Oid>,
    files: &[(&[u8], Oid)],
) -> Result<(Oid, Oid)> {
    let entries: Vec<TreeEntry<'_>> = files
        .iter()
        .map(|(name, oid)| TreeEntry {
            mode: TreeMode::Regular,
            name,
            oid: *oid,
        })
        .collect();
    let tree = block_on(write_object(txn, ObjectKind::Tree, &encode_tree(&entries)))?;
    Ok((commit_on(txn, parents, tree)?, tree))
}

fn commit_on<T: Transaction + Send>(txn: &mut T, parents: Vec<Oid>, tree: Oid) -> Result<Oid> {
    let who = Identity {
        name: "A U Thor".into(),
        email: "author@example.com".into(),
        time: rand::random_range(0..1 << 31),
        offset: 0,
    };
    let commit = Commit {
        tree,
        parents,
        author: who.clone(),
        committer: who,
        message: String::new(),
    };
    block_on(write_object(txn, ObjectKind::Commit, &commit.to_bytes()))
}

/// Writes `files`, named by `/`-separated paths, as nested trees.
#[cfg(feature = "tachyon-db")]
fn tree<T: Transaction + Send>(txn: &mut T, files: &BTreeMap<String, Oid>) -> Result<Oid> {
    let mut dirs: BTreeMap<&str, BTreeMap<String, Oid>> = BTreeMap::new();
    let mut entries = Vec::new();
    for (path, oid) in files {
        match path.split_once('/') {
            Some((dir, rest)) => {
                dirs.entry(dir).or_default().insert(rest.to_owned(), *oid);
            }
            None => entries.push((path.as_str(), TreeMode::Regular, *oid)),
        }
    }
    for (dir, files) in &dirs {
        entries.push((dir, TreeMode::Tree, tree(txn, files)?));
    }
    let entries: Vec<TreeEntry<'_>> = entries
        .iter()
        .map(|(name, mode, oid)| TreeEntry {
            mode: *mode,
            name: name.as_bytes(),
            oid: *oid,
        })
        .collect();
    block_on(write_object(txn, ObjectKind::Tree, &encode_tree(&entries)))
}

/// Every object of each kind a pack from `store` holds.
fn pack_objects<S: Store + Sync>(
    store: &S,
    wants: &[Oid],
    haves: &[Oid],
) -> Result<HashSet<(Oid, ObjectKind)>> {
    pack_objects_with(store, wants, haves, PackOptions::default())
}

fn pack_objects_with<S: Store + Sync>(
    store: &S,
    wants: &[Oid],
    haves: &[Oid],
    options: PackOptions,
) -> Result<HashSet<(Oid, ObjectKind)>> {
    let pack = block_on(async {
        let mut stream = PackStream::new(store, wants, haves, &Shallow::default(), options).await?;
        let mut pack = Vec::new();
        while let Some(chunk) = stream.next().await? {
            // 64 KiB, and the checksum at the end.
            assert!(
                chunk.len() <= (64 << 10) + 32,
                "pack chunk of {} bytes",
                chunk.len()
            );
            pack.extend(chunk);
        }
        Ok::<_, Error>(pack)
    })?;
    let mut decoder = PackDecoder::new(FORMAT, &pack, Limits::default())?;
    let mut sent = HashSet::new();
    loop {
        match decoder.step()? {
            Step::Entry(entry) => sent.insert((entry.oid(), entry.kind())),
            Step::NeedBase(oid) => return Err(Error::Missing(oid)),
            Step::Done => return Ok(sent),
        };
    }
}

#[test]
fn include_tag_adds_the_tags_of_what_is_sent() -> Result<()> {
    let store = MemoryStore::new(FORMAT);
    let mut txn = store.begin();
    let file = blob(&mut txn)?;
    let (old, _) = commit(&mut txn, vec![], &[(b"f", file)])?;
    let file = blob(&mut txn)?;
    let (new, _) = commit(&mut txn, vec![old], &[(b"f", file)])?;
    let mut tag = |object, kind| {
        let tag = Tag {
            object,
            kind,
            name: rand::random::<u64>().to_string(),
            tagger: None,
            message: String::new(),
        };
        block_on(write_object(&mut txn, ObjectKind::Tag, &tag.to_bytes()))
    };
    let on_old = tag(old, ObjectKind::Commit)?;
    let on_new = tag(new, ObjectKind::Commit)?;
    let outer = tag(on_new, ObjectKind::Tag)?;
    let updates = [
        ("refs/heads/main", new),
        ("refs/tags/old", on_old),
        ("refs/tags/new", outer),
    ]
    .map(|(name, oid)| RefUpdate {
        name: name.into(),
        old: None,
        new: Some(oid),
    });
    assert!(block_on(txn.update_refs(&updates))?);
    block_on(txn.finish())?;

    let tags = |tags| -> Result<HashSet<Oid>> {
        let options = PackOptions {
            tags,
            ..PackOptions::default()
        };
        let sent = pack_objects_with(&store, &[new], &[old], options)?;
        Ok(sent
            .into_iter()
            .filter(|(_, kind)| *kind == ObjectKind::Tag)
            .map(|(oid, _)| oid)
            .collect())
    };
    assert_eq!(tags(Tags::Included)?, HashSet::from([on_new, outer]));
    assert!(tags(Tags::Wanted)?.is_empty());
    Ok(())
}

#[test]
fn compare_lists_parents_before_children_across_merges() -> Result<()> {
    let store = MemoryStore::new(FORMAT);
    let mut txn = store.begin();
    let (base, _) = commit(&mut txn, vec![], &[])?;
    let (fork, _) = commit(&mut txn, vec![base], &[])?;
    let (left, _) = commit(&mut txn, vec![fork], &[])?;
    let (left_tip, _) = commit(&mut txn, vec![left], &[])?;
    let (right, _) = commit(&mut txn, vec![fork], &[])?;
    let (merge, _) = commit(&mut txn, vec![right, left_tip], &[])?;
    block_on(txn.finish())?;

    let compare = block_on(walk::compare(&store, base, merge, 100))?;
    assert_eq!(compare.merge_base, Some(base));
    let at = |oid| compare.ahead.iter().position(|ahead| *ahead == oid);
    let edges = [
        (fork, base),
        (left, fork),
        (left_tip, left),
        (right, fork),
        (merge, right),
        (merge, left_tip),
    ];
    for (child, parent) in edges {
        assert!(at(child) > at(parent));
    }
    assert_eq!(compare.ahead.len(), 5);
    Ok(())
}

#[test]
fn packs_leave_out_what_any_have_reaches() -> Result<()> {
    let store = MemoryStore::new(FORMAT);
    let mut txn = store.begin();
    let (kept, added) = (blob(&mut txn)?, blob(&mut txn)?);
    let (old, _) = commit(&mut txn, vec![], &[(b"a", kept)])?;
    let (new, new_tree) = commit(&mut txn, vec![old], &[(b"a", kept), (b"b", added)])?;
    block_on(txn.finish())?;

    // A blob among the haves, as a client may name any object it has.
    let sent = pack_objects(&store, &[new], &[kept, old])?;
    let expected = HashSet::from([
        (new, ObjectKind::Commit),
        (new_tree, ObjectKind::Tree),
        (added, ObjectKind::Blob),
    ]);
    assert_eq!(sent, expected);
    Ok(())
}

#[cfg(feature = "tachyon-db")]
#[test]
fn compare_stops_where_indexed_histories_meet()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let db = tachyon_db::Db::in_memory(tachyon_db::Options::default())?;
    let (tx, repo) = (db.begin_write()?, rand::random());
    TachyonStore::create(&tx, repo, FORMAT)?;
    tx.commit()?;
    let store = TachyonStore::open(&db, repo)?.ok_or("repository missing")?;
    let mut txn = store.begin()?;
    let (mut base, _) = commit(&mut txn, vec![], &[])?;
    for _ in 0..1000 {
        base = commit(&mut txn, vec![base], &[])?.0;
    }
    let (head, _) = commit(&mut txn, vec![base], &[])?;
    block_on(txn.finish())?;

    let compare = block_on(walk::compare(&store.snapshot()?, base, head, 10))?;
    assert_eq!(compare.ahead, [head]);
    assert_eq!(compare.merge_base, Some(base));
    Ok(())
}

/// Everything `tips` reach, found without any index.
#[cfg(feature = "tachyon-db")]
fn reachable<S: Store + Sync>(store: &S, tips: &[Oid]) -> Result<HashSet<(Oid, ObjectKind)>> {
    let mut found = HashSet::new();
    let mut stack: Vec<_> = tips.iter().map(|tip| (*tip, ObjectKind::Commit)).collect();
    while let Some((oid, kind)) = stack.pop() {
        if !found.insert((oid, kind)) || kind == ObjectKind::Blob {
            continue;
        }
        let body = block_on(store.read(oid))?.ok_or(Error::Missing(oid))?.body;
        stack.extend(object::links(FORMAT, kind, &body)?);
    }
    Ok(found)
}

/// Sets `path`, dropping any file or directory that would clash with it.
#[cfg(feature = "tachyon-db")]
fn set(files: &mut BTreeMap<String, Oid>, path: String, oid: Oid) {
    files.retain(|name, _| {
        !path.starts_with(&format!("{name}/")) && !name.starts_with(&format!("{path}/"))
    });
    files.insert(path, oid);
}

#[cfg(feature = "tachyon-db")]
#[test]
fn packs_match_a_full_walk_whether_or_not_commits_are_indexed()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let db = tachyon_db::Db::in_memory(tachyon_db::Options::default())?;
    let (tx, repo) = (db.begin_write()?, rand::random());
    TachyonStore::create(&tx, repo, FORMAT)?;
    tx.commit()?;
    let store = TachyonStore::open(&db, repo)?.ok_or("repository missing")?;

    let mut txn = store.begin()?;
    let mut big = BTreeMap::new();
    // Long names pass the budget's slack in few entries.
    for name in 0..700 {
        big.insert(format!("big/{name:0>200}"), blob(&mut txn)?);
    }
    let big_tree = tree(&mut txn, &big)?;
    let root = commit_on(&mut txn, vec![], big_tree)?;
    block_on(txn.finish())?;
    // Flipping back to an old tree adds no tree bytes, so diffing it runs out of budget.
    let mut txn = store.begin()?;
    let empty = tree(&mut txn, &BTreeMap::new())?;
    let emptied = commit_on(&mut txn, vec![root], empty)?;
    let restored = commit_on(&mut txn, vec![emptied], big_tree)?;
    block_on(txn.finish())?;
    assert!(block_on(store.snapshot()?.introduced(root))?.is_some());
    assert!(block_on(store.snapshot()?.introduced(restored))?.is_none());

    let mut history = vec![
        (root, big.clone()),
        (emptied, BTreeMap::new()),
        (restored, big),
    ];
    let pick = |history: &[(Oid, BTreeMap<String, Oid>)]| {
        history
            .get(rand::random_range(..history.len()))
            .cloned()
            .ok_or("empty history")
    };
    let random_path = || {
        let names = (0..rand::random_range(1..=3)).map(|_| rand::random_range('a'..='c'));
        names.map(String::from).collect::<Vec<_>>().join("/")
    };
    for _ in 0..6 {
        let mut txn = store.begin()?;
        for _ in 0..6 {
            let (parent, mut files) = pick(&history)?;
            let mut parents = vec![parent];
            match rand::random_range(0..5) {
                0 => set(&mut files, random_path(), blob(&mut txn)?),
                1 => files.retain(|_, _| rand::random_ratio(3, 4)),
                // A revert, or a blob moved in from elsewhere in history.
                2 => files = pick(&history)?.1,
                3 => {
                    if let Some(old) = pick(&history)?.1.into_values().next() {
                        set(&mut files, random_path(), old);
                    }
                }
                _ => {
                    let (other, theirs) = pick(&history)?;
                    if other != parent {
                        parents.push(other);
                        for (path, oid) in theirs {
                            if rand::random() {
                                set(&mut files, path, oid);
                            }
                        }
                    }
                }
            }
            let tree = tree(&mut txn, &files)?;
            history.push((commit_on(&mut txn, parents, tree)?, files));
        }
        block_on(txn.finish())?;
    }

    let snapshot = store.snapshot()?;
    for _ in 0..16 {
        let wants = [pick(&history)?.0];
        let haves: Vec<Oid> = (0..rand::random_range(0..3))
            .map(|_| pick(&history).map(|(oid, _)| oid))
            .collect::<std::result::Result<_, _>>()?;
        let sent = pack_objects(&snapshot, &wants, &haves)?;
        let wanted = reachable(&snapshot, &wants)?;
        let had = reachable(&snapshot, &haves)?;
        assert!(sent.is_subset(&wanted));
        assert!(wanted.difference(&had).all(|object| sent.contains(object)));
    }
    Ok(())
}

#[cfg(feature = "tachyon-db")]
#[test]
fn abbreviated_ids_find_only_commits() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let db = tachyon_db::Db::in_memory(tachyon_db::Options::default())?;
    let (tx, repo) = (db.begin_write()?, rand::random());
    TachyonStore::create(&tx, repo, FORMAT)?;
    tx.commit()?;
    let store = TachyonStore::open(&db, repo)?.ok_or("repository missing")?;
    let mut txn = store.begin()?;
    let mut commits = Vec::new();
    for _ in 0..300 {
        let file = blob(&mut txn)?;
        // Some are shallow, their parent absent, which leaves them out of the commit index.
        let absent = rand::random::<[u8; 32]>();
        let parents = Oid::from_bytes(absent.get(..FORMAT.oid_len()).ok_or("short id")?)
            .filter(|_| rand::random())
            .into_iter()
            .collect();
        commits.push(commit(&mut txn, parents, &[(b"f", file)])?.0);
    }
    block_on(txn.finish())?;

    let snapshot = store.snapshot()?;
    let hex = commits.first().ok_or("no commits")?.to_hex();
    for len in [0, 1, 2, 3, FORMAT.hex_len()] {
        let prefix = hex.get(..len).ok_or("short id")?;
        let mut expected: Vec<Oid> = commits
            .iter()
            .copied()
            .filter(|oid| oid.to_hex().starts_with(prefix))
            .collect();
        expected.sort();
        assert_eq!(snapshot.find_commits(prefix, usize::MAX)?, expected);
    }
    assert_eq!(snapshot.find_commits("G", 2)?, []);
    Ok(())
}

/// Writes a shallow `main` and a `side` branch off it, deletes `side` and collects: what
/// only `side` and an orphan held goes, while `main`, shared blobs and `keep` stay. Unless
/// told the root of `main` is shallow, its missing parent is damage, and nothing goes.
fn collect_drops_what_no_ref_reaches<T: Transaction + Send + Sync>(
    begin: impl Fn() -> Result<T>,
) -> Result<()> {
    let mut txn = begin()?;
    let mut live = HashSet::new();
    let absent = Oid::from_bytes(&rand::random::<[u8; 32]>()).ok_or(Error::Invalid("id"))?;
    let shared = blob(&mut txn)?;
    let mut main = absent;
    let mut root = None;
    for _ in 0..rand::random_range(1..6) {
        let file = blob(&mut txn)?;
        let (tip, tree) = commit(&mut txn, vec![main], &[(b"f", file), (b"g", shared)])?;
        live.extend([file, tree, tip]);
        root.get_or_insert(tip);
        main = tip;
    }
    let kept = blob(&mut txn)?;
    live.extend([shared, kept]);
    let mut garbage = HashSet::from([blob(&mut txn)?]);
    let mut side = main;
    for _ in 0..rand::random_range(1..6) {
        let file = blob(&mut txn)?;
        let (tip, tree) = commit(&mut txn, vec![side], &[(b"f", file), (b"g", shared)])?;
        garbage.extend([file, tree, tip]);
        side = tip;
    }
    let update = |name: &str, old, new| RefUpdate {
        name: name.to_owned(),
        old,
        new,
    };
    let created = [
        update("refs/heads/main", None, Some(main)),
        update("refs/heads/side", None, Some(side)),
    ];
    assert!(block_on(txn.update_refs(&created))?);
    block_on(txn.finish())?;

    let left =
        || -> Result<HashSet<Oid>> { Ok(block_on(begin()?.objects())?.into_iter().collect()) };
    let before = left()?;
    let collect = |shallow: &[Oid]| {
        let mut txn = begin()?;
        let deleted = update("refs/heads/side", Some(side), None);
        assert!(block_on(txn.update_refs(&[deleted]))?);
        block_on(gc::collect(txn, &[kept], shallow))
    };
    assert!(matches!(collect(&[]), Err(Error::Missing(oid)) if oid == absent));
    assert_eq!(left()?, before);
    assert_eq!(collect(&Vec::from_iter(root))?, garbage.len());
    assert_eq!(left()?, live);
    Ok(())
}

#[test]
fn collect_drops_what_no_ref_reaches_in_memory() -> Result<()> {
    let store = MemoryStore::new(FORMAT);
    collect_drops_what_no_ref_reaches(|| Ok(store.begin()))
}

/// A commit naming an unreachable blob is written while a collection runs: whichever of the
/// two finishes last fails, so neither the blob goes from under the commit nor the commit
/// arrives without it.
#[test]
fn collecting_while_objects_arrive_leaves_none_incomplete() -> Result<()> {
    for collect_first in [true, false] {
        let store = MemoryStore::new(FORMAT);
        let mut txn = store.begin();
        let file = blob(&mut txn)?;
        block_on(txn.finish())?;

        let mut ingest = store.begin();
        let (tip, _) = commit(&mut ingest, vec![], &[(b"f", file)])?;
        let (collected, ingested) = if collect_first {
            let collected = block_on(gc::collect(store.begin(), &[], &[]));
            (collected, block_on(ingest.finish()))
        } else {
            let collecting = store.begin();
            let ingested = block_on(ingest.finish());
            (block_on(gc::collect(collecting, &[], &[])), ingested)
        };
        assert_ne!(collected.is_ok(), ingested.is_ok());
        let has = |oid| -> Result<bool> { Ok(block_on(store.info(oid))?.is_some()) };
        assert_eq!(has(tip)?, has(file)?);
    }
    Ok(())
}

#[cfg(feature = "tachyon-db")]
#[test]
fn collect_drops_what_no_ref_reaches_in_tachyon()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let db = tachyon_db::Db::in_memory(tachyon_db::Options::default())?;
    let (tx, repo) = (db.begin_write()?, rand::random());
    TachyonStore::create(&tx, repo, FORMAT)?;
    tx.commit()?;
    let store = TachyonStore::open(&db, repo)?.ok_or("repository missing")?;
    collect_drops_what_no_ref_reaches(|| store.begin())?;
    Ok(())
}

#[cfg(feature = "tachyon-db")]
#[test]
fn handles_stop_working_once_their_repository_goes()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let db = tachyon_db::Db::in_memory(tachyon_db::Options::default())?;
    let (tx, repo) = (db.begin_write()?, rand::random());
    TachyonStore::create(&tx, repo, FORMAT)?;
    tx.commit()?;
    let old = TachyonStore::open(&db, repo)?.ok_or("repository missing")?;

    // Removed within the handle's own transaction, nothing it wrote lands.
    let mut txn = old.begin()?;
    blob(&mut txn)?;
    TachyonStore::remove(txn.get_mut(), repo)?;
    assert!(block_on(txn.finish()).is_err());
    assert_eq!(block_on(old.snapshot()?.objects())?, []);

    let tx = db.begin_write()?;
    TachyonStore::remove(&tx, repo)?;
    TachyonStore::create(&tx, repo, ObjectFormat::Sha1)?;
    tx.commit()?;
    assert!(old.snapshot().is_err() && old.begin().is_err());
    let new = TachyonStore::open(&db, repo)?.ok_or("repository missing")?;
    assert_eq!(new.snapshot()?.format(), ObjectFormat::Sha1);
    // A transaction of the caller's finds the repository in its own database.
    let format = TachyonStore::transaction(db.begin_write()?, repo)?.format();
    assert_eq!(format, ObjectFormat::Sha1);
    assert!(TachyonStore::transaction(db.begin_write()?, repo.wrapping_add(1)).is_err());
    Ok(())
}

/// A gitlink names no object of the repository, even when its id is one, so a commit turning
/// it into a file of that id adds the file.
#[cfg(feature = "tachyon-db")]
#[test]
fn packs_send_a_file_that_replaces_a_gitlink_of_its_id()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let db = tachyon_db::Db::in_memory(tachyon_db::Options::default())?;
    let (tx, repo) = (db.begin_write()?, rand::random());
    TachyonStore::create(&tx, repo, FORMAT)?;
    tx.commit()?;
    let store = TachyonStore::open(&db, repo)?.ok_or("repository missing")?;

    let mut txn = store.begin()?;
    // Past a pack chunk, so it spans several.
    let mut body = vec![0; 200 << 10];
    rand::fill(body.as_mut_slice());
    let file = block_on(write_object(&mut txn, ObjectKind::Blob, &body))?;
    let tree = |mode| {
        let entry = TreeEntry {
            mode,
            name: b"x",
            oid: file,
        };
        encode_tree(&[entry])
    };
    let linked = block_on(write_object(
        &mut txn,
        ObjectKind::Tree,
        &tree(TreeMode::Gitlink),
    ))?;
    let linked = commit_on(&mut txn, vec![], linked)?;
    let filed = block_on(write_object(
        &mut txn,
        ObjectKind::Tree,
        &tree(TreeMode::Regular),
    ))?;
    let filed = commit_on(&mut txn, vec![linked], filed)?;
    block_on(txn.finish())?;

    let snapshot = store.snapshot()?;
    assert!(block_on(snapshot.introduced(filed))?.is_some());
    for haves in [&[][..], &[linked]] {
        assert!(pack_objects(&snapshot, &[filed], haves)?.contains(&(file, ObjectKind::Blob)));
    }
    Ok(())
}
