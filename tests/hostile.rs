//! Objects, refs, advertisements and requests crafted to escape a checkout, smuggle in lines,
//! reach hidden history or exhaust the server.

use rust_git::archive::{Archive, ArchiveFormat, ArchiveOptions};
use rust_git::blame::blame;
use rust_git::client::Remote;
use rust_git::merge::{self, Labels};
use rust_git::object::{self, Commit, Identity, ObjectKind, Tag, TreeEntry, TreeMode, encode_tree};
use rust_git::pkt_line;
use rust_git::refs::RefUpdate;
use rust_git::refs::Report;
use rust_git::server::{AdvertisedRef, Advertisement, CommandSession, apply_updates};
#[cfg(feature = "tachyon-db")]
use rust_git::store::TachyonStore;
use rust_git::store::{MemoryStore, Transaction, block_on, write_object};
use rust_git::walk::Log;
use rust_git::{Error, ObjectFormat, Oid, Result};

const FORMAT: ObjectFormat = ObjectFormat::Sha256;

fn random_oid() -> Result<Oid> {
    Oid::from_bytes(&rand::random::<[u8; 32]>()).ok_or(Error::Invalid("oid"))
}

fn random_case(name: &str) -> String {
    name.chars()
        .map(|char| {
            if rand::random() {
                char.to_ascii_uppercase()
            } else {
                char
            }
        })
        .collect()
}

/// A name some filesystem reads as `.git`.
fn dotgit_alias() -> String {
    if rand::random() {
        let ignored = ['\u{200c}', '\u{202e}', '\u{206a}', '\u{feff}'];
        let mut name: Vec<char> = random_case(".git").chars().collect();
        for _ in 0..rand::random_range(1..4) {
            let at = rand::random_range(0..=name.len());
            let char = ignored.get(rand::random_range(0..ignored.len()));
            name.insert(at, char.copied().unwrap_or_default());
        }
        return name.into_iter().collect();
    }
    let base = random_case(if rand::random() { ".git" } else { "git~1" });
    let tail: String = (0..rand::random_range(0..4))
        .map(|_| if rand::random() { '.' } else { ' ' })
        .collect();
    let stream = if rand::random() { ":$DATA" } else { "" };
    let dir = if rand::random() { "dir\\" } else { "" };
    format!("{dir}{base}{tail}{stream}")
}

/// A name some filesystem reads as `.gitmodules`.
fn gitmodules_alias() -> String {
    if rand::random() {
        let mut name: Vec<char> = random_case(".gitmodules").chars().collect();
        name.insert(rand::random_range(1..=name.len()), '\u{200d}');
        return name.into_iter().collect();
    }
    let base = match rand::random_range(0..3) {
        0 => random_case(".gitmodules"),
        1 => format!("{}~{}", random_case("gitmod"), rand::random_range(1..=4)),
        _ => format!("{}~{}", random_case("gi7eba"), rand::random_range(1..=9)),
    };
    let tail: String = (0..rand::random_range(0..4))
        .map(|_| if rand::random() { '.' } else { ' ' })
        .collect();
    let stream = if rand::random() { ":$DATA" } else { "" };
    let dir = if rand::random() { "dir\\" } else { "" };
    format!("{dir}{base}{tail}{stream}")
}

/// A tree body in the given order, unlike `encode_tree`.
fn raw_tree(entries: &[(TreeMode, &[u8], Oid)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (mode, name, oid) in entries {
        body.extend_from_slice(mode.stored().as_bytes());
        body.push(b' ');
        body.extend_from_slice(name);
        body.push(0);
        body.extend_from_slice(oid.as_bytes());
    }
    body
}

#[test]
fn trees_git_would_reject_are_invalid() -> Result<()> {
    let oid = random_oid()?;
    let valid = |entries: &[(TreeMode, &[u8], Oid)]| {
        object::valid(FORMAT, ObjectKind::Tree, &raw_tree(entries))
    };

    let alias = dotgit_alias();
    assert!(
        !valid(&[(TreeMode::Tree, alias.as_bytes(), oid)]),
        "{alias:?}"
    );
    for lookalike in [".gitignore", "git~10", ".git-x", "dir\\.github"] {
        assert!(
            valid(&[(TreeMode::Tree, lookalike.as_bytes(), oid)]),
            "{lookalike}"
        );
    }

    // Old clients follow a symlinked `.gitmodules` out of the checkout; git's fsck refuses one.
    let alias = gitmodules_alias();
    assert!(
        !valid(&[(TreeMode::Symlink, alias.as_bytes(), oid)]),
        "{alias:?}"
    );
    assert!(valid(&[(TreeMode::Regular, alias.as_bytes(), oid)]));
    for lookalike in [
        "gitmodules",
        ".gitmodulesx",
        "GITMOD~5",
        "gi7eba~12",
        "gi7eb~1",
    ] {
        assert!(
            valid(&[(TreeMode::Symlink, lookalike.as_bytes(), oid)]),
            "{lookalike}"
        );
    }

    let (a, b) = (
        format!("{:x}", rand::random::<u64>()),
        format!("{:x}", rand::random::<u64>()),
    );
    let (low, high) = if a < b { (a, b) } else { (b, a) };
    let low = (TreeMode::Regular, low.as_bytes(), oid);
    let high = (TreeMode::Regular, high.as_bytes(), oid);
    assert!(valid(&[low, high]));
    assert!(!valid(&[high, low]));

    // Sorted, as a directory sorts as if named `x/`, yet `x` twice.
    let twice = [
        TreeEntry {
            mode: TreeMode::Symlink,
            name: low.1,
            oid,
        },
        TreeEntry {
            mode: TreeMode::Tree,
            name: low.1,
            oid,
        },
    ];
    assert!(!object::valid(
        FORMAT,
        ObjectKind::Tree,
        &encode_tree(&twice)
    ));
    Ok(())
}

#[test]
fn names_cannot_smuggle_in_headers() -> Result<()> {
    let who = |name: &str| Identity {
        name: name.into(),
        email: "a@example.com".into(),
        time: rand::random_range(0..1 << 31),
        offset: 0,
    };
    let committer = who("C O Mitter");
    let commit = Commit {
        tree: random_oid()?,
        parents: vec![random_oid()?],
        author: Identity {
            email: "x> 0 +0000\ncommitter Evil <e".into(),
            ..who("A U Thor\nparent 00")
        },
        committer: committer.clone(),
        message: String::new(),
    };
    let body = commit.to_bytes();
    let parsed = Commit::parse(&body).ok_or(Error::Invalid("commit"))?;
    assert_eq!(
        (parsed.parents, parsed.committer),
        (commit.parents, committer)
    );

    let text = String::from_utf8_lossy(&body);
    let (headers, message) = text.split_once("\n\n").ok_or(Error::Invalid("commit"))?;
    let mut headers: Vec<&str> = headers.lines().collect();
    let other = rand::random_range(1..headers.len());
    headers.swap(0, other);
    let swapped = format!("{}\n\n{message}", headers.join("\n"));
    assert_eq!(Commit::parse(swapped.as_bytes()), None);

    let tag = Tag {
        object: random_oid()?,
        kind: ObjectKind::Commit,
        name: "v1\ntagger Evil <e> 0 +0000".into(),
        tagger: None,
        message: String::new(),
    };
    let parsed = Tag::parse(&tag.to_bytes()).ok_or(Error::Invalid("tag"))?;
    assert_eq!(
        (parsed.name.as_str(), parsed.tagger),
        ("v1tagger Evil <e> 0 +0000", None)
    );
    Ok(())
}

#[test]
fn ref_names_and_prefixes_cannot_escape() -> Result<()> {
    let store = MemoryStore::new(FORMAT);
    let mut txn = store.begin();
    assert!(block_on(txn.set_head("refs/heads/main\nx")).is_err());
    let archive = ArchiveOptions {
        prefix: "project/../../".into(),
        ..ArchiveOptions::new(ArchiveFormat::Tar)
    };
    assert!(block_on(Archive::new(&store, FORMAT.null(), archive)).is_err());
    // Git allows `\` in names, which Windows extractors split paths at.
    let archive_of = |name: &str, prefix: &str| -> Result<()> {
        block_on(async {
            let mut txn = store.begin();
            let oid = write_object(&mut txn, ObjectKind::Blob, b"x\n").await?;
            let entry = TreeEntry {
                mode: TreeMode::Regular,
                name: name.as_bytes(),
                oid,
            };
            let tree = write_object(&mut txn, ObjectKind::Tree, &encode_tree(&[entry])).await?;
            txn.finish().await?;
            let options = ArchiveOptions {
                prefix: prefix.into(),
                ..ArchiveOptions::new(ArchiveFormat::Zip)
            };
            Archive::new(&store, tree, options).await.map(drop)
        })
    };
    let escaping = [
        r"..\..\evil",
        r"a\..\..\evil",
        r"\evil",
        r"C:\evil",
        "c:evil",
    ];
    let name = escaping.get(rand::random_range(0..escaping.len()));
    assert!(archive_of("file", r"project\").is_ok());
    assert!(matches!(
        archive_of(name.copied().unwrap_or_default(), ""),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        archive_of(r".\evil", r"project\."),
        Err(Error::Invalid(_))
    ));

    let oid = random_oid()?;
    let reference = |name: &str| AdvertisedRef {
        name: name.into(),
        oid,
        peeled: None,
    };
    let advertise = |head: &str, name: &str| {
        Advertisement {
            format: FORMAT,
            head: Some(head.into()),
            refs: vec![reference(name)],
        }
        .upload_pack(false)
    };
    assert!(advertise("refs/heads/main", "refs/heads/main").is_ok());
    assert!(advertise("refs/heads/main multi_ack", "refs/heads/main").is_err());
    assert!(advertise("refs/heads/main", "refs/heads/a\0side-band").is_err());

    let remote = |second: &str| -> Result<Remote> {
        let mut data = Vec::new();
        let first = format!("{oid} refs/heads/main\0symref=HEAD:refs/../x object-format=sha256\n");
        pkt_line::encode(first.as_bytes(), &mut data)?;
        pkt_line::encode(format!("{} .have\n", random_oid()?).as_bytes(), &mut data)?;
        pkt_line::encode(format!("{oid} {second}\n").as_bytes(), &mut data)?;
        pkt_line::flush(&mut data);
        Remote::parse(&data)
    };
    let parsed = remote("refs/tags/v1")?.advertisement;
    assert_eq!(parsed.head, None);
    assert_eq!(
        parsed.refs,
        [reference("refs/heads/main"), reference("refs/tags/v1")]
    );
    assert!(remote("refs/tags/../../config").is_err());
    Ok(())
}

#[test]
fn push_reports_cannot_drive_a_terminal() -> Result<()> {
    let control = char::from(rand::random_range(1..b' '));
    let mut data = Vec::new();
    pkt_line::encode(format!("unpack {control}]0;title\n").as_bytes(), &mut data)?;
    pkt_line::encode(
        format!("ng refs/heads/main {control}[2Jstale\n").as_bytes(),
        &mut data,
    )?;
    pkt_line::flush(&mut data);
    let report = Report::parse(&data)?;
    assert_eq!(report.unpack, Err("?]0;title".into()));
    assert_eq!(
        report.refs,
        [("refs/heads/main".into(), Err("?[2Jstale".into()))]
    );
    Ok(())
}

fn random_blob<T: Transaction + Send>(txn: &mut T) -> Result<Oid> {
    let body = rand::random::<u128>().to_string();
    block_on(write_object(txn, ObjectKind::Blob, body.as_bytes()))
}

fn tree_of<T: Transaction + Send>(txn: &mut T, entries: &[(TreeMode, &[u8], Oid)]) -> Result<Oid> {
    let entries: Vec<TreeEntry<'_>> = entries
        .iter()
        .map(|(mode, name, oid)| TreeEntry {
            mode: *mode,
            name,
            oid: *oid,
        })
        .collect();
    block_on(write_object(txn, ObjectKind::Tree, &encode_tree(&entries)))
}

fn commit_of<T: Transaction + Send>(txn: &mut T, parents: Vec<Oid>) -> Result<Oid> {
    let file = random_blob(txn)?;
    let tree = tree_of(txn, &[(TreeMode::Regular, b"file", file)])?;
    commit_of_tree(txn, tree, parents)
}

fn commit_of_tree<T: Transaction + Send>(txn: &mut T, tree: Oid, parents: Vec<Oid>) -> Result<Oid> {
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

fn v2_command(command: &str, args: &[String]) -> Result<Vec<u8>> {
    let mut request = Vec::new();
    pkt_line::encode(format!("command={command}\n").as_bytes(), &mut request)?;
    pkt_line::delimiter(&mut request);
    for arg in args {
        pkt_line::encode(format!("{arg}\n").as_bytes(), &mut request)?;
    }
    pkt_line::flush(&mut request);
    Ok(request)
}

#[test]
fn shallow_lines_cannot_unshallow_hidden_history() -> Result<()> {
    let store = MemoryStore::new(FORMAT);
    let mut txn = store.begin();
    let main = commit_of(&mut txn, Vec::new())?;
    // A force-pushed branch that no ref reaches, until garbage collection.
    let secret = commit_of(&mut txn, Vec::new())?;
    let hidden = commit_of(&mut txn, vec![secret])?;
    let update = RefUpdate {
        name: "refs/heads/main".into(),
        old: None,
        new: Some(main),
    };
    block_on(txn.update_refs(&[update]))?;
    block_on(txn.finish())?;

    let deepen: &[&str] = if rand::random() {
        &["deepen-relative", "deepen 1"]
    } else {
        &["deepen 2147483647"]
    };
    let mut args = vec![format!("want {main}"), format!("shallow {hidden}")];
    args.extend(deepen.iter().map(|line| (*line).to_owned()));
    args.push("done".into());
    let mut session = CommandSession::new(&block_on(Advertisement::load(&store))?);
    let response = block_on(session.receive(&store, &v2_command("fetch", &args)?))?;
    let pack = session.take_pack().ok_or(Error::Invalid("no pack"))?;
    assert_eq!(pack.wants, [main]);
    assert!(!response.windows(9).any(|window| window == b"unshallow"));
    Ok(())
}

#[test]
fn ls_refs_lists_each_ref_once_however_prefixes_overlap() -> Result<()> {
    let names = [
        "refs/heads/main",
        "refs/heads/maint",
        "refs/notes/x",
        "refs/tags/v1",
    ];
    let refs = names
        .iter()
        .map(|name| {
            Ok(AdvertisedRef {
                name: (*name).into(),
                oid: random_oid()?,
                peeled: None,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let advertisement = Advertisement {
        format: FORMAT,
        head: None,
        refs: refs.iter().rev().cloned().collect(),
    };
    let mut prefixes = [
        "refs/heads/main",
        "refs/tags/",
        "refs/heads/",
        "refs/heads/ma",
    ];
    let first = rand::random_range(0..prefixes.len());
    prefixes.swap(0, first);
    let args: Vec<String> = prefixes
        .iter()
        .map(|prefix| format!("ref-prefix {prefix}"))
        .collect();
    let mut session = CommandSession::new(&advertisement);
    let store = MemoryStore::new(FORMAT);
    let response = block_on(session.receive(&store, &v2_command("ls-refs", &args)?))?;
    let mut remote = Remote::parse(&advertisement.upload_pack_v2()?)?;
    remote.read_ls_refs(&response)?;
    let mut expected = refs;
    expected.retain(|reference| !reference.name.starts_with("refs/notes/"));
    assert_eq!(remote.advertisement.refs, expected);
    Ok(())
}

#[test]
fn trees_nested_past_the_stack_still_merge() -> Result<()> {
    let store = MemoryStore::new(FORMAT);
    let mut txn = store.begin();
    let depth = rand::random_range(5_000..8_000);
    let nest = |txn: &mut _, file| -> Result<Oid> {
        let mut tree = tree_of(txn, &[(TreeMode::Regular, b"file", file)])?;
        for _ in 0..depth {
            tree = tree_of(txn, &[(TreeMode::Tree, b"d", tree)])?;
        }
        Ok(tree)
    };
    let root = |txn: &mut _, deep, top| {
        tree_of(
            txn,
            &[
                (TreeMode::Tree, b"d", deep),
                (TreeMode::Regular, b"top", top),
            ],
        )
    };
    let (blob_base, blob_theirs) = (random_blob(&mut txn)?, random_blob(&mut txn)?);
    let (deep_base, deep_theirs) = (nest(&mut txn, blob_base)?, nest(&mut txn, blob_theirs)?);
    let (top_base, top_ours) = (random_blob(&mut txn)?, random_blob(&mut txn)?);
    let base = root(&mut txn, deep_base, top_base)?;
    let ours = root(&mut txn, deep_base, top_ours)?;
    let theirs = root(&mut txn, deep_theirs, top_base)?;
    let expected = root(&mut txn, deep_theirs, top_ours)?;
    let labels = Labels {
        ours: "ours",
        theirs: "theirs",
    };
    let merged = block_on(merge::trees(
        &mut txn,
        Some(base),
        ours,
        theirs,
        labels,
        1 << 20,
    ))?;
    assert_eq!((merged.tree, merged.conflicts), (expected, Vec::new()));
    Ok(())
}

#[test]
fn requests_trickled_in_are_answered_as_whole_ones() -> Result<()> {
    let store = MemoryStore::new(FORMAT);
    let mut txn = store.begin();
    let main = commit_of(&mut txn, Vec::new())?;
    let update = RefUpdate {
        name: "refs/heads/main".into(),
        old: None,
        new: Some(main),
    };
    block_on(txn.update_refs(&[update]))?;
    block_on(txn.finish())?;

    let mut args = vec![format!("want {main}")];
    for _ in 0..rand::random_range(1..2_000) {
        args.push(format!("have {}", random_oid()?));
    }
    args.push("done".into());
    let mut request = v2_command("ls-refs", &[])?;
    request.extend(v2_command("fetch", &args)?);
    let advertisement = block_on(Advertisement::load(&store))?;
    let mut whole = CommandSession::new(&advertisement);
    let expected = block_on(whole.receive(&store, &request))?;
    let mut trickled = CommandSession::new(&advertisement);
    let mut response = Vec::new();
    let mut rest = request.as_slice();
    while !rest.is_empty() {
        let (chunk, tail) = rest.split_at(rand::random_range(1..=rest.len().min(100)));
        response.extend(block_on(trickled.receive(&store, chunk))?);
        rest = tail;
    }
    assert_eq!(response, expected);
    assert_eq!(trickled.take_pack(), whole.take_pack());
    Ok(())
}

#[test]
fn archives_of_tree_bombs_stop_at_the_limit() -> Result<()> {
    let store = MemoryStore::new(FORMAT);
    let mut txn = store.begin();
    let names: Vec<Vec<u8>> = (0..16).map(|i| format!("{i:x}").into_bytes()).collect();
    let mut tree = block_on(write_object(&mut txn, ObjectKind::Blob, b""))?;
    let mut mode = TreeMode::Regular;
    // 16^5 empty files from five small trees.
    for _ in 0..5 {
        let entries: Vec<_> = names
            .iter()
            .map(|name| (mode, name.as_slice(), tree))
            .collect();
        tree = tree_of(&mut txn, &entries)?;
        mode = TreeMode::Tree;
    }
    block_on(txn.finish())?;
    let mut options = ArchiveOptions::new(ArchiveFormat::Zip);
    options.limit = rand::random_range(0..1 << 24);
    let archive = block_on(Archive::new(&store, tree, options));
    assert!(matches!(archive, Err(Error::TooLarge(_))));
    Ok(())
}

#[test]
fn tags_past_peeling_leave_the_repository_fetchable() -> Result<()> {
    let store = MemoryStore::new(FORMAT);
    let mut txn = store.begin();
    let main = commit_of(&mut txn, Vec::new())?;
    let (mut object, mut kind) = (main, ObjectKind::Commit);
    // Every tag of one deep chain has a ref, and so has one too large to peel.
    let mut refs = vec![("refs/heads/main".to_owned(), main, None)];
    for depth in 0..rand::random_range(16..40) {
        let tag = Tag {
            object,
            kind,
            name: format!("t{depth}"),
            tagger: None,
            message: String::new(),
        };
        (object, kind) = (
            block_on(write_object(&mut txn, ObjectKind::Tag, &tag.to_bytes()))?,
            ObjectKind::Tag,
        );
        refs.push((
            format!("refs/tags/{depth:02}"),
            object,
            (depth < 15).then_some(main),
        ));
    }
    let large = Tag {
        object: main,
        kind: ObjectKind::Commit,
        name: "large".into(),
        tagger: None,
        message: "a".repeat(1 << 20),
    };
    let large = block_on(write_object(&mut txn, ObjectKind::Tag, &large.to_bytes()))?;
    refs.push(("refs/tags/large".to_owned(), large, None));
    let updates: Vec<RefUpdate> = refs
        .iter()
        .map(|(name, new, _)| RefUpdate {
            name: name.clone(),
            old: None,
            new: Some(*new),
        })
        .collect();
    assert!(block_on(txn.update_refs(&updates))?);
    block_on(txn.finish())?;

    let advertisement = block_on(Advertisement::load(&store))?;
    let advertised: Vec<_> = advertisement
        .refs
        .into_iter()
        .map(|reference| (reference.name, reference.oid, reference.peeled))
        .collect();
    assert_eq!(advertised, refs);
    assert_eq!(block_on(rust_git::client::local_haves(&store, 2))?, [main]);
    Ok(())
}

#[test]
fn files_of_countless_lines_are_neither_merged_nor_blamed() -> Result<()> {
    let store = MemoryStore::new(FORMAT);
    let mut txn = store.begin();
    let mut sides = Vec::new();
    for first in [&b"base"[..], b"ours", b"theirs"] {
        let body = [first, &b"\n".repeat((1 << 21) + 1)].concat();
        let blob = block_on(write_object(&mut txn, ObjectKind::Blob, &body))?;
        let entries = [(TreeMode::Regular, &b"f"[..], blob)];
        sides.push(tree_of(&mut txn, &entries)?);
    }
    let [base, ours, theirs] = sides[..] else {
        return Err(Error::Invalid("sides"));
    };
    let labels = Labels {
        ours: "ours",
        theirs: "theirs",
    };
    let merged = block_on(merge::trees(&mut txn, Some(base), ours, theirs, labels, 10))?;
    assert_eq!((merged.tree, merged.conflicts.len()), (ours, 1));

    let commit = commit_of_tree(&mut txn, ours, vec![])?;
    let blamed = block_on(blame(&txn, commit, "f", 10));
    assert!(matches!(blamed, Err(Error::TooLarge(_))));
    Ok(())
}

#[test]
fn a_log_of_a_path_nothing_touches_stops_at_its_limit() -> Result<()> {
    let store = MemoryStore::new(FORMAT);
    let mut txn = store.begin();
    let mut tip = commit_of(&mut txn, vec![])?;
    let commits = rand::random_range(2..50);
    for _ in 1..commits {
        tip = commit_of(&mut txn, vec![tip])?;
    }
    block_on(txn.finish())?;
    let first = |limit| -> Result<_> {
        let log = block_on(Log::new(&store, &[tip]))?;
        block_on(log.path("absent").limit(limit).next(&store))
    };
    assert_eq!(first(commits)?, None);
    assert!(matches!(first(commits - 1), Err(Error::TooLarge(_))));
    Ok(())
}

/// Git keeps refs as files, so none can be named as a directory of another, whatever the batch.
fn refs_cannot_nest<T: Transaction + Send>(mut txn: T) -> Result<()> {
    let tip = commit_of(&mut txn, vec![])?;
    let update = |name: &str, old, new| RefUpdate {
        name: name.to_owned(),
        old,
        new,
    };
    assert!(block_on(txn.update_refs(&[update(
        "refs/heads/a",
        None,
        Some(tip)
    )]))?);
    for name in ["refs/heads/a/b", "refs/heads"] {
        let report = block_on(apply_updates(&mut txn, &[update(name, None, Some(tip))]))?;
        let refused = Err("ref name conflicts with another ref".to_owned());
        assert_eq!(report.refs, [(name.to_owned(), refused)]);
    }
    let both = [
        update("refs/tags/x", None, Some(tip)),
        update("refs/tags/x/y", None, Some(tip)),
    ];
    assert!(block_on(txn.update_refs(&both)).is_err());
    // A ref deleted in the same batch makes way.
    let moved = [
        update("refs/heads/a", Some(tip), None),
        update("refs/heads/a/b", None, Some(tip)),
    ];
    assert!(block_on(txn.update_refs(&moved))?);
    Ok(())
}

#[test]
fn refs_cannot_nest_in_any_store() -> std::result::Result<(), Box<dyn std::error::Error>> {
    refs_cannot_nest(MemoryStore::new(FORMAT).begin())?;
    #[cfg(feature = "tachyon-db")]
    {
        let db = tachyon_db::Db::in_memory(tachyon_db::Options::default())?;
        let (tx, repo) = (db.begin_write()?, rand::random());
        TachyonStore::create(&tx, repo, FORMAT)?;
        tx.commit()?;
        let store = TachyonStore::open(&db, repo)?.ok_or("repository missing")?;
        refs_cannot_nest(store.begin()?)?;
    }
    Ok(())
}
