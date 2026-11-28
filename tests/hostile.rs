//! Objects, refs and advertisements crafted to escape a checkout or smuggle in lines.

use rust_git::archive::{Archive, ArchiveFormat, ArchiveOptions};
use rust_git::client::Remote;
use rust_git::object::{self, Commit, Identity, ObjectKind, Tag, TreeEntry, TreeMode, encode_tree};
use rust_git::pkt_line;
use rust_git::refs::Report;
use rust_git::server::{AdvertisedRef, Advertisement};
use rust_git::store::{MemoryStore, Transaction, block_on, write_object};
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
    let escaping = [r"..\..\evil", r"a\..\..\evil", r"\evil"];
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
