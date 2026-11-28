//! Interoperability with the `git` binary, which must be on `PATH`.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rust_git::archive::{Archive, ArchiveFormat, ArchiveOptions};
use rust_git::blame::blame;
use rust_git::client::{FetchResponse, Push, Remote, fetch_request};
use rust_git::object::{Commit, Identity, ObjectKind, TreeEntry, TreeMode, encode_tree};
use rust_git::refs::{RefUpdate, Report};
use rust_git::server::{self, Advertisement, PushRequest, UploadSession, receive};
use rust_git::store::{MemoryStore, Store, Transaction, block_on, write_object};
#[cfg(feature = "tachyon-db")]
use rust_git::store::{TachyonSnapshot, TachyonStore, TachyonTransaction};
use rust_git::{Limits, ObjectFormat, Oid, diff, pack};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const FORMATS: [ObjectFormat; 2] = [ObjectFormat::Sha1, ObjectFormat::Sha256];

/// A scratch directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("rust-git-{:016x}", rand::random::<u64>()));
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

fn git(dir: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "http.postBuffer=524288000",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.com")
        .env("GIT_COMMITTER_NAME", "C O Mitter")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(input)?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(output.stdout)
}

fn rev_parse(dir: &Path, spec: &str) -> Result<Oid> {
    let hex = git(dir, &["rev-parse", spec], b"")?;
    Ok(Oid::from_hex(hex.trim_ascii()).ok_or("rev-parse")?)
}

/// Commits random files, some in a subdirectory and some edited from the last commit so packs
/// carry deltas.
fn commit_random(dir: &Path, commits: usize) -> Result {
    std::fs::create_dir_all(dir.join("sub"))?;
    for _ in 0..commits {
        let mut text = std::fs::read_to_string(dir.join("sub/shared")).unwrap_or_default();
        for _ in 0..rand::random_range(1..50) {
            writeln!(text, "{:x}", rand::random::<u128>())?;
        }
        std::fs::write(dir.join("sub/shared"), text)?;
        let name = format!("file-{:08x}", rand::random::<u32>());
        let mut binary = vec![0; rand::random_range(0..4096)];
        rand::fill(binary.as_mut_slice());
        std::fs::write(dir.join(name), binary)?;
        git(dir, &["add", "-A"], b"")?;
        git(dir, &["commit", "-qm", "random"], b"")?;
    }
    Ok(())
}

fn new_repo(scratch: &Scratch, name: &str, format: ObjectFormat, bare: bool) -> Result<PathBuf> {
    let dir = scratch.0.join(name);
    let format = format!("--object-format={}", format.name());
    let mut args = vec!["init", "-q", format.as_str()];
    if bare {
        args.push("--bare");
    }
    args.push(name);
    git(&scratch.0, &args, b"")?;
    Ok(dir)
}

/// A repository the test server can serve.
trait Backend: Clone + Send + 'static {
    type Snapshot: Store + Sync;
    type Txn: Transaction + Send;
    fn snapshot(&self) -> Self::Snapshot;
    fn begin(&self) -> Result<Self::Txn>;
}

impl Backend for MemoryStore {
    type Snapshot = Self;
    type Txn = rust_git::store::MemoryTransaction;
    fn snapshot(&self) -> Self {
        self.clone()
    }
    fn begin(&self) -> Result<Self::Txn> {
        Ok(Self::begin(self))
    }
}

#[cfg(feature = "tachyon-db")]
impl Backend for TachyonStore {
    type Snapshot = TachyonSnapshot;
    type Txn = TachyonTransaction;
    fn snapshot(&self) -> TachyonSnapshot {
        Self::snapshot(self)
    }
    fn begin(&self) -> Result<TachyonTransaction> {
        Ok(Self::begin(self)?)
    }
}

/// Serves `backend` over smart HTTP until the test ends, as `git http-backend` would.
fn serve<B: Backend>(backend: B) -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/repo", listener.local_addr()?);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            drop(respond(&backend, stream));
        }
    });
    Ok(url)
}

fn respond<B: Backend>(backend: &B, stream: TcpStream) -> Result {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut target = String::new();
    reader.read_line(&mut target)?;
    let (mut length, mut gzip) = (0, false);
    loop {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        let header = header.trim_end().to_ascii_lowercase();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("content-length:") {
            length = value.trim().parse()?;
        }
        gzip |= header == "content-encoding: gzip";
        if header.starts_with("transfer-encoding:") {
            return Err("unexpected chunked request".into());
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    if gzip {
        body = server::gunzip(&body, 8 << 20)?;
    }

    let store = &backend.snapshot();
    let txn = if target.contains("/git-receive-pack ") {
        Some(backend.begin()?)
    } else {
        None
    };
    let (kind, response) = block_on(async {
        let advertisement = Advertisement::load(store).await?;
        let path = target.split(' ').nth(1).unwrap_or_default();
        if path.ends_with("service=git-upload-pack") {
            Ok((
                "upload-pack-advertisement",
                advertisement.upload_pack(true)?,
            ))
        } else if path.ends_with("service=git-receive-pack") {
            Ok((
                "receive-pack-advertisement",
                advertisement.receive_pack(true)?,
            ))
        } else if path.ends_with("/git-upload-pack") {
            let mut session = UploadSession::new(&advertisement);
            let mut response = session.receive(store, &body).await?;
            if let Some(request) = session.take_pack() {
                let mut pack = request.stream(store).await?;
                while let Some(chunk) = pack.next().await? {
                    response.extend(chunk);
                }
            }
            Ok(("upload-pack-result", response))
        } else {
            let request = PushRequest::parse(&body)?;
            let txn = txn.ok_or(rust_git::Error::Invalid("unknown path"))?;
            let report = receive(txn, &request, Limits::default()).await?;
            Ok(("receive-pack-result", report.encode()?))
        }
    })
    .map_err(|error: rust_git::Error| error.to_string())?;
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-{kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.len()
    )?;
    stream.write_all(&response)?;
    Ok(())
}

/// Fetches `dir`'s `main` into a new store with our client, in randomly cut chunks.
fn fetch(dir: &Path, format: ObjectFormat) -> Result<(MemoryStore, Oid)> {
    let advertised = git(
        dir,
        &["upload-pack", "--stateless-rpc", "--advertise-refs", "."],
        b"",
    )?;
    let remote = Remote::parse(&advertised)?;
    let main = remote.get("refs/heads/main").ok_or("no main")?;
    let request = fetch_request(&remote, &[main], &[])?.ok_or("nothing to fetch")?;
    let response = git(dir, &["upload-pack", "--stateless-rpc", "."], &request)?;
    let mut reader = FetchResponse::new(&remote);
    let mut received = Vec::new();
    for chunk in response.chunks(rand::random_range(1..4096)) {
        reader.receive(chunk, &mut received)?;
    }
    reader.finish()?;

    let store = MemoryStore::new(format);
    let mut txn = store.begin();
    block_on(pack::ingest(&mut txn, &received, Limits::default()))?;
    let update = RefUpdate {
        name: "refs/heads/main".into(),
        old: None,
        new: Some(main),
    };
    assert!(block_on(txn.update_refs(&[update]))?);
    block_on(txn.finish())?;
    Ok((store, main))
}

#[test]
fn git_pushes_to_and_clones_from_our_server() -> Result {
    for format in FORMATS {
        serve_git(&MemoryStore::new(format), format)?;
        #[cfg(feature = "tachyon-db")]
        {
            let db = tachyon_db::Db::in_memory(tachyon_db::Options::default())?;
            let (tx, repo) = (db.begin_write()?, rand::random());
            TachyonStore::create(&tx, repo, format)?;
            tx.commit()?;
            serve_git(
                &TachyonStore::open(&db, repo)?.ok_or("repository missing")?,
                format,
            )?;
        }
    }
    Ok(())
}

fn serve_git<B: Backend>(backend: &B, format: ObjectFormat) -> Result {
    let scratch = Scratch::new()?;
    let url = serve(backend.clone())?;
    let origin = new_repo(&scratch, "origin", format, false)?;
    commit_random(&origin, 5)?;
    git(&origin, &["tag", "-am", "release", "v1"], b"")?;
    git(&origin, &["push", "-q", &url, "main", "v1"], b"")?;
    let refs = block_on(backend.snapshot().refs())?;
    assert_eq!(
        refs.get("refs/heads/main"),
        Some(&rev_parse(&origin, "main")?)
    );
    assert_eq!(refs.get("refs/tags/v1"), Some(&rev_parse(&origin, "v1")?));

    git(&scratch.0, &["clone", "-q", &url, "clone"], b"")?;
    let clone = scratch.0.join("clone");
    git(&clone, &["fsck", "--strict"], b"")?;
    assert_eq!(rev_parse(&clone, "HEAD")?, rev_parse(&origin, "main")?);

    // Incremental both ways: a thin pack in, then a negotiated fetch out.
    commit_random(&clone, 3)?;
    git(&clone, &["push", "-q", "origin", "main"], b"")?;
    // Unpushed history makes the fetch negotiate over many haves, which git gzips.
    git(&origin, &["checkout", "-qb", "side"], b"")?;
    commit_random(&origin, 40)?;
    git(&origin, &["checkout", "-q", "main"], b"")?;
    git(&origin, &["pull", "-q", "--ff-only", &url, "main"], b"")?;
    git(&origin, &["fsck", "--strict"], b"")?;
    assert_eq!(rev_parse(&origin, "main")?, rev_parse(&clone, "main")?);

    let stale = PushRequest {
        updates: vec![RefUpdate {
            name: "refs/heads/main".into(),
            old: Some(rev_parse(&origin, "main~1")?),
            new: Some(rev_parse(&origin, "main~2")?),
        }],
        report_status: true,
        pack: None,
    };
    assert!(!block_on(receive(backend.begin()?, &stale, Limits::default()))?.is_ok());
    let refs = block_on(backend.snapshot().refs())?;
    assert_eq!(
        refs.get("refs/heads/main"),
        Some(&rev_parse(&origin, "main")?)
    );
    git(&origin, &["push", "-q", &url, ":refs/tags/v1"], b"")?;
    assert!(!block_on(backend.snapshot().refs())?.contains_key("refs/tags/v1"));
    Ok(())
}

#[test]
fn our_client_fetches_from_and_pushes_to_git() -> Result {
    for format in FORMATS {
        let scratch = Scratch::new()?;
        let source = new_repo(&scratch, "source", format, false)?;
        commit_random(&source, 4)?;
        let (store, main) = fetch(&source, format)?;

        let tip = block_on(store.read(main))?.ok_or("tip missing")?;
        let parent = Commit::parse(&tip.body).ok_or("tip")?;
        let blob = block_on(async {
            let mut txn = store.begin();
            let mut data = vec![0; rand::random_range(1..4096)];
            rand::fill(data.as_mut_slice());
            let blob = write_object(&mut txn, ObjectKind::Blob, &data).await?;
            let entry = TreeEntry {
                mode: TreeMode::Regular,
                name: b"ours",
                oid: blob,
            };
            let tree = write_object(&mut txn, ObjectKind::Tree, &encode_tree(&[entry])).await?;
            let who = Identity {
                name: "Our Client".into(),
                email: "client@example.com".into(),
                time: rand::random_range(1_000_000_000..2_000_000_000),
                offset: 120,
            };
            let commit = Commit {
                tree,
                parents: vec![main],
                author: who.clone(),
                committer: who,
                message: "ours\n".into(),
            };
            let commit = write_object(&mut txn, ObjectKind::Commit, &commit.to_bytes()).await?;
            txn.finish().await?;
            Ok::<_, rust_git::Error>((blob, commit))
        })?;
        assert_ne!(parent.tree, blob.0);

        let advertised = git(
            &source,
            &["receive-pack", "--stateless-rpc", "--advertise-refs", "."],
            b"",
        )?;
        let remote = Remote::parse(&advertised)?;
        let update = RefUpdate {
            name: "refs/heads/ours".into(),
            old: None,
            new: Some(blob.1),
        };
        let request = block_on(async {
            let push = Push::new(&store, &remote, &[update]).await?;
            let mut request = push.commands;
            if let Some(mut pack) = push.pack {
                while let Some(chunk) = pack.next().await? {
                    request.extend(chunk);
                }
            }
            Ok::<_, rust_git::Error>(request)
        })?;
        let report = git(&source, &["receive-pack", "--stateless-rpc", "."], &request)?;
        assert!(Report::parse(&report)?.is_ok());
        git(&source, &["fsck", "--strict"], b"")?;
        assert_eq!(rev_parse(&source, "refs/heads/ours")?, blob.1);
    }
    Ok(())
}

/// Rewrites `notes` with some lines dropped and new unique ones put in, so the best line
/// matching is unambiguous and any minimal diff agrees with git's.
fn edit_notes(dir: &Path) -> Result {
    let text = std::fs::read_to_string(dir.join("notes")).unwrap_or_default();
    let mut lines: Vec<String> = text
        .lines()
        .filter(|_| rand::random_ratio(4, 5))
        .map(str::to_owned)
        .collect();
    for _ in 0..rand::random_range(1..20) {
        let at = rand::random_range(0..=lines.len());
        lines.insert(at, format!("{:032x}", rand::random::<u128>()));
    }
    let mut text = lines.join("\n");
    if rand::random() {
        text.push('\n');
    }
    std::fs::write(dir.join("notes"), text)?;
    Ok(())
}

#[test]
fn diffs_apply_with_git_and_blame_matches_it() -> Result {
    for format in FORMATS {
        let scratch = Scratch::new()?;
        let repo = new_repo(&scratch, "repo", format, false)?;
        commit_random(&repo, 2)?;
        for _ in 0..6 {
            edit_notes(&repo)?;
            git(&repo, &["add", "-A"], b"")?;
            git(&repo, &["commit", "-qm", "notes"], b"")?;
        }
        edit_notes(&repo)?;
        std::fs::rename(repo.join("sub/shared"), repo.join("moved"))?;
        let names: [&[u8]; 3] = [b"sub/new", b"odd \"na\\me\"\t\n", b"latin\xe9"];
        for name in names {
            let body = format!("{:x}\n", rand::random::<u128>());
            std::fs::write(repo.join(OsStr::from_bytes(name)), body)?;
        }
        git(&repo, &["add", "-A"], b"")?;
        git(&repo, &["update-index", "--chmod=+x", "notes"], b"")?;
        git(&repo, &["commit", "-qm", "last"], b"")?;
        let (store, head) = fetch(&repo, format)?;

        let tree = |spec: &str| rev_parse(&repo, &format!("{spec}^{{tree}}"));
        let changes = block_on(diff::trees(
            &store,
            Some(tree("HEAD~1")?),
            Some(tree("HEAD")?),
            10_000,
        ))?;
        assert!(
            changes
                .iter()
                .any(|change| change.old_path.as_deref() == Some(&b"sub/shared"[..]))
        );
        let mut patch = Vec::new();
        for change in &changes {
            let body = |side: Option<(Oid, TreeMode)>| -> Result<Vec<u8>> {
                Ok(match side {
                    Some((oid, _)) => block_on(store.read(oid))?.ok_or("blob missing")?.body,
                    None => Vec::new(),
                })
            };
            patch.extend(diff::patch(
                change,
                &body(change.old)?,
                &body(change.new)?,
                3,
            ));
        }
        git(&repo, &["checkout", "-qf", "HEAD~1"], b"")?;
        git(&repo, &["apply", "--index", "-"], &patch)?;
        let written = git(&repo, &["write-tree"], b"")?;
        assert_eq!(Oid::from_hex(written.trim_ascii()), Some(tree("main")?));

        let ours = block_on(blame(&store, head, "notes", 100))?.ok_or("no notes")?;
        let porcelain = String::from_utf8(git(
            &repo,
            &[
                "blame",
                "--first-parent",
                "--porcelain",
                "main",
                "--",
                "notes",
            ],
            b"",
        )?)?;
        let theirs: Vec<(Option<Oid>, usize)> = porcelain
            .lines()
            .filter_map(|line| {
                let mut fields = line.split(' ');
                let oid = Oid::from_hex(fields.next()?.as_bytes())?;
                let original: usize = fields.next()?.parse().ok()?;
                fields.next()?;
                Some((Some(oid), original))
            })
            .collect();
        let ours: Vec<(Option<Oid>, usize)> = ours
            .iter()
            .map(|origin| (Some(origin.commit), origin.line.saturating_add(1)))
            .collect();
        assert_eq!(ours, theirs);
    }
    Ok(())
}

#[test]
fn archives_extract_like_git_archive() -> Result {
    let scratch = Scratch::new()?;
    let repo = new_repo(&scratch, "repo", ObjectFormat::Sha256, false)?;
    let deep: Vec<String> = (0..8)
        .map(|_| format!("{:016x}", rand::random::<u64>()))
        .collect();
    let deep = repo.join(deep.join("/"));
    std::fs::create_dir_all(&deep)?;
    std::fs::write(deep.join("long"), rand::random::<u64>().to_string())?;
    std::os::unix::fs::symlink("sub/shared", repo.join("link"))?;
    std::fs::write(repo.join("tool"), b"#!/bin/sh\n")?;
    std::fs::write(repo.join(OsStr::from_bytes(b"latin\xe9")), b"not UTF-8\n")?;
    std::fs::set_permissions(
        repo.join("tool"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )?;
    commit_random(&repo, 2)?;
    let (store, head) = fetch(&repo, ObjectFormat::Sha256)?;
    let commit = Commit::parse(&block_on(store.read(head))?.ok_or("head")?.body).ok_or("commit")?;

    let expected = scratch.0.join("expected");
    std::fs::create_dir(&expected)?;
    let theirs = git(
        &repo,
        &["archive", "--format=tar", "--prefix=p/", "main"],
        b"",
    )?;
    let extract = |dir: &Path, args: &[&str], input: &[u8]| -> Result {
        let mut child = Command::new(args.first().ok_or("tool")?)
            .args(args.get(1..).unwrap_or_default())
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        child.stdin.take().ok_or("stdin")?.write_all(input)?;
        if child.wait()?.success() {
            Ok(())
        } else {
            Err(format!("{args:?} failed").into())
        }
    };
    extract(&expected, &["tar", "-x"], &theirs)?;

    for (format, tool) in [
        (ArchiveFormat::Zip, &["unzip", "-q", "/dev/stdin"][..]),
        (ArchiveFormat::Tar, &["tar", "-x"][..]),
        (ArchiveFormat::TarGz, &["tar", "-xz"][..]),
    ] {
        let options = ArchiveOptions {
            prefix: "p/".into(),
            time: commit.committer.time,
            ..ArchiveOptions::new(format)
        };
        let bytes = block_on(async {
            let mut archive = Archive::new(&store, commit.tree, options).await?;
            let size = archive.size();
            let mut bytes = Vec::new();
            while let Some(chunk) = archive.next().await? {
                bytes.extend(chunk);
            }
            assert!(size.is_none_or(|size| Some(size) == u64::try_from(bytes.len()).ok()));
            Ok::<_, rust_git::Error>(bytes)
        })?;
        let ours = scratch.0.join(format!("{format:?}"));
        std::fs::create_dir(&ours)?;
        // unzip can't seek a pipe, so it reads a file and nothing from stdin.
        let input = if tool.contains(&"/dev/stdin") {
            &[][..]
        } else {
            &bytes[..]
        };
        let file = scratch.0.join("archive");
        std::fs::write(&file, &bytes)?;
        let tool: Vec<&str> = tool
            .iter()
            .map(|arg| {
                if *arg == "/dev/stdin" {
                    file.to_str().unwrap_or_default()
                } else {
                    arg
                }
            })
            .collect();
        extract(&ours, &tool, input)?;
        let same = Command::new("diff")
            .args(["-r", "--no-dereference"])
            .arg(&expected)
            .arg(&ours)
            .status()?;
        assert!(same.success(), "{format:?} differs from git archive");
        let executable = std::fs::metadata(ours.join("p/tool"))?;
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&executable.permissions()) & 0o111,
            0o111
        );
    }
    Ok(())
}
