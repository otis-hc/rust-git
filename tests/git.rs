//! Interoperability with the `git` binary, which must be on `PATH`.

use std::collections::HashSet;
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
#[cfg(feature = "tachyon-db")]
use rust_git::gc;
use rust_git::merge::{self, Labels, Picked};
use rust_git::object::{Commit, Identity, ObjectKind, TreeEntry, TreeMode, encode_tree};
use rust_git::pack::Deepen;
use rust_git::refs::{RefUpdate, Report};
use rust_git::server::{self, Advertisement, CommandSession, PushRequest, UploadSession, receive};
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
    git_env(dir, args, input, &[])
}

fn git_env(dir: &Path, args: &[&str], input: &[u8], env: &[(&str, &str)]) -> Result<Vec<u8>> {
    let output = run_git(dir, args, input, env)?;
    if !output.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(output.stdout)
}

fn run_git(
    dir: &Path,
    args: &[&str],
    input: &[u8],
    env: &[(&str, &str)],
) -> Result<std::process::Output> {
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
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(input)?;
    Ok(child.wait_with_output()?)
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
    fn snapshot(&self) -> Result<Self::Snapshot>;
    fn begin(&self) -> Result<Self::Txn>;
}

impl Backend for MemoryStore {
    type Snapshot = Self;
    type Txn = rust_git::store::MemoryTransaction;
    fn snapshot(&self) -> Result<Self> {
        Ok(self.clone())
    }
    fn begin(&self) -> Result<Self::Txn> {
        Ok(Self::begin(self))
    }
}

#[cfg(feature = "tachyon-db")]
impl Backend for TachyonStore {
    type Snapshot = TachyonSnapshot;
    type Txn = TachyonTransaction;
    fn snapshot(&self) -> Result<TachyonSnapshot> {
        Ok(Self::snapshot(self)?)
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
    let (mut length, mut gzip, mut v2) = (0, false, false);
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
        v2 |= header.starts_with("git-protocol:") && header.contains("version=2");
        if header.starts_with("transfer-encoding:") {
            return Err("unexpected chunked request".into());
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    if gzip {
        body = server::gunzip(&body, 8 << 20)?;
    }

    let store = &backend.snapshot()?;
    let txn = if target.contains("/git-receive-pack ") {
        Some(backend.begin()?)
    } else {
        None
    };
    let (kind, response) = block_on(async {
        let advertisement = Advertisement::load(store).await?;
        let path = target.split(' ').nth(1).unwrap_or_default();
        if path.ends_with("service=git-upload-pack") {
            let advertised = if v2 {
                advertisement.upload_pack_v2()?
            } else {
                advertisement.upload_pack(true)?
            };
            Ok(("upload-pack-advertisement", advertised))
        } else if path.ends_with("/git-upload-pack") && v2 {
            let mut session = CommandSession::new(&advertisement);
            let mut response = session.receive(store, &body).await?;
            while let Some(request) = session.take_pack() {
                let mut pack = request.stream(store).await?;
                while let Some(chunk) = pack.next().await? {
                    response.extend(chunk);
                }
                response.extend(session.receive(store, &[]).await?);
            }
            Ok(("upload-pack-result", response))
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

/// Fetches `dir`'s `main` into a new store with our client over protocol `version`, in
/// randomly cut chunks. Returns the store, `main` and the store's shallow commits.
fn fetch(
    dir: &Path,
    format: ObjectFormat,
    version: u8,
    deepen: Option<&Deepen>,
) -> Result<(MemoryStore, Oid, Vec<Oid>)> {
    let upload_pack = |args: &[&str], input: &[u8]| -> Result<Vec<u8>> {
        let mut command = vec!["upload-pack"];
        command.extend(args);
        git_env(
            dir,
            &command,
            input,
            &[("GIT_PROTOCOL", &format!("version={version}"))],
        )
    };
    let advertised = upload_pack(&["--stateless-rpc", "--advertise-refs", "."], b"")?;
    let mut remote = Remote::parse(&advertised)?;
    assert_eq!(remote.v2, version == 2);
    if remote.v2 {
        let listed = upload_pack(&["--stateless-rpc", "."], &remote.ls_refs_request(&[])?)?;
        remote.read_ls_refs(&listed)?;
    }
    let main = remote.get("refs/heads/main").ok_or("no main")?;
    let request = fetch_request(&remote, &[main], &[], &[], deepen)?.ok_or("nothing to fetch")?;
    let response = upload_pack(&["--stateless-rpc", "."], &request)?;
    let mut reader = FetchResponse::new(&remote);
    let mut received = Vec::new();
    for chunk in response.chunks(rand::random_range(1..4096)) {
        reader.receive(chunk, &mut received)?;
    }
    let mut shallow = Vec::new();
    reader.update_shallow(&mut shallow);
    reader.finish()?;

    let store = MemoryStore::new(format);
    let mut txn = store.begin();
    block_on(pack::ingest(
        &mut txn,
        &received,
        Limits::default(),
        &shallow,
    ))?;
    let update = RefUpdate {
        name: "refs/heads/main".into(),
        old: None,
        new: Some(main),
    };
    assert!(block_on(txn.update_refs(&[update]))?);
    block_on(txn.finish())?;
    Ok((store, main, shallow))
}

#[test]
fn git_pushes_to_and_clones_from_our_server() -> Result {
    for format in FORMATS {
        for version in ["0", "2"] {
            serve_git(&MemoryStore::new(format), format, version)?;
            #[cfg(feature = "tachyon-db")]
            {
                let db = tachyon_db::Db::in_memory(tachyon_db::Options::default())?;
                let (tx, repo) = (db.begin_write()?, rand::random());
                TachyonStore::create(&tx, repo, format)?;
                tx.commit()?;
                serve_git(
                    &TachyonStore::open(&db, repo)?.ok_or("repository missing")?,
                    format,
                    version,
                )?;
            }
        }
    }
    Ok(())
}

fn commit_count(dir: &Path) -> Result<usize> {
    let count = git(dir, &["rev-list", "--count", "HEAD"], b"")?;
    Ok(std::str::from_utf8(&count)?.trim().parse()?)
}

fn serve_git<B: Backend>(backend: &B, format: ObjectFormat, version: &str) -> Result {
    let scratch = Scratch::new()?;
    let url = serve(backend.clone())?;
    let protocol = format!("protocol.version={version}");
    let fetching = |dir: &Path, args: &[&str]| -> Result<Vec<u8>> {
        git(dir, &[&["-c", protocol.as_str()], args].concat(), b"")
    };
    let origin = new_repo(&scratch, "origin", format, false)?;
    commit_random(&origin, 5)?;
    git(&origin, &["tag", "-am", "release", "v1"], b"")?;
    git(&origin, &["push", "-q", &url, "main", "v1"], b"")?;
    let refs = block_on(backend.snapshot()?.refs())?;
    assert_eq!(
        refs.get("refs/heads/main"),
        Some(&rev_parse(&origin, "main")?)
    );
    assert_eq!(refs.get("refs/tags/v1"), Some(&rev_parse(&origin, "v1")?));

    fetching(&scratch.0, &["clone", "-q", &url, "clone"])?;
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
    fetching(&origin, &["pull", "-q", "--ff-only", &url, "main"])?;
    git(&origin, &["fsck", "--strict"], b"")?;
    assert_eq!(rev_parse(&origin, "main")?, rev_parse(&clone, "main")?);

    // Shallow by depth, by excluded ref and relative depth, pushed from, then unshallowed.
    let file_url = format!("file://{}", origin.display());
    fetching(&scratch.0, &["clone", "-q", "--depth=1", &url, "shallow"])?;
    let shallow = scratch.0.join("shallow");
    assert_eq!(commit_count(&shallow)?, 1);
    fetching(&shallow, &["fetch", "-q", "--shallow-exclude=v1", "origin"])?;
    assert_eq!(commit_count(&shallow)?, 3);
    fetching(&shallow, &["fetch", "-q", "--deepen=2", "origin"])?;
    assert_eq!(commit_count(&shallow)?, 5);
    let ours = std::fs::read_to_string(shallow.join(".git/shallow"))?;
    fetching(
        &scratch.0,
        &["clone", "-q", "--depth=5", &file_url, "reference"],
    )?;
    let theirs = std::fs::read_to_string(scratch.0.join("reference/.git/shallow"))?;
    assert_eq!(ours, theirs);
    commit_random(&shallow, 1)?;
    git(&shallow, &["push", "-q", "origin", "main"], b"")?;
    fetching(&shallow, &["fetch", "-q", "--unshallow", "origin"])?;
    assert!(!shallow.join(".git/shallow").exists());
    assert_eq!(commit_count(&shallow)?, 9);
    git(&shallow, &["fsck", "--strict"], b"")?;
    fetching(&origin, &["pull", "-q", "--ff-only", &url, "main"])?;

    let stale = PushRequest {
        updates: vec![RefUpdate {
            name: "refs/heads/main".into(),
            old: Some(rev_parse(&origin, "main~1")?),
            new: Some(rev_parse(&origin, "main~2")?),
        }],
        report_status: true,
        shallow: Vec::new(),
        pack: None,
    };
    assert!(!block_on(receive(backend.begin()?, &stale, Limits::default()))?.is_ok());
    let refs = block_on(backend.snapshot()?.refs())?;
    assert_eq!(
        refs.get("refs/heads/main"),
        Some(&rev_parse(&origin, "main")?)
    );
    git(&origin, &["push", "-q", &url, ":refs/tags/v1"], b"")?;
    assert!(!block_on(backend.snapshot()?.refs())?.contains_key("refs/tags/v1"));
    Ok(())
}

#[test]
fn our_client_fetches_from_and_pushes_to_git() -> Result {
    for (format, version) in FORMATS
        .into_iter()
        .flat_map(|format| [(format, 0), (format, 2)])
    {
        let scratch = Scratch::new()?;
        let source = new_repo(&scratch, "source", format, false)?;
        commit_random(&source, 4)?;
        let (store, main, shallow) = fetch(&source, format, version, Some(&Deepen::Depth(2)))?;
        assert_eq!(shallow, [rev_parse(&source, "main~1")?]);
        assert!(block_on(store.info(rev_parse(&source, "main~2")?))?.is_none());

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
            let push = Push::new(&store, &remote, std::slice::from_ref(&update), &shallow).await?;
            let mut request = push.commands;
            if let Some(mut pack) = push.pack {
                while let Some(chunk) = pack.next().await? {
                    request.extend(chunk);
                }
            }
            Ok::<_, rust_git::Error>(request)
        })?;
        let report = git(&source, &["receive-pack", "--stateless-rpc", "."], &request)?;
        assert!(Report::parse(&report)?.confirms(&[update]));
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
            commit_random(&repo, rand::random_range(0..3))?;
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
        let (store, head, _) = fetch(&repo, format, 0, None)?;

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
    let (store, head, _) = fetch(&repo, ObjectFormat::Sha256, 2, None)?;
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

/// Points `main` back past commits whose objects git's pack made the delta bases of older ones,
/// then collects: exactly what `main` reaches stays, rebuilt whole where its base went, as a
/// base kept would lack the objects it links to.
#[test]
#[cfg(feature = "tachyon-db")]
fn collecting_leaves_no_delta_base_behind() -> Result {
    let scratch = Scratch::new()?;
    for format in FORMATS {
        let dir = new_repo(&scratch, format.name(), format, false)?;
        commit_random(&dir, 8)?;
        let pack = git(&dir, &["pack-objects", "--stdout", "--revs"], b"HEAD\n")?;

        let db = tachyon_db::Db::in_memory(tachyon_db::Options::default())?;
        let (tx, repo) = (db.begin_write()?, rand::random());
        TachyonStore::create(&tx, repo, format)?;
        tx.commit()?;
        let store = TachyonStore::open(&db, repo)?.ok_or("repository missing")?;
        let mut txn = store.begin()?;
        block_on(pack::ingest(&mut txn, &pack, Limits::default(), &[]))?;
        let main = RefUpdate {
            name: "refs/heads/main".into(),
            old: None,
            new: Some(rev_parse(&dir, "HEAD~4")?),
        };
        assert!(block_on(txn.update_refs(&[main]))?);
        let live = block_on(gc::live(&txn, &[], &[]))?;
        let mut orphaned = false;
        for oid in &live {
            let base = block_on(txn.stored(*oid))?.and_then(|stored| stored.base);
            orphaned |= base.is_some_and(|base| !live.contains(&base));
        }
        assert!(orphaned, "no delta on an object to collect");
        block_on(gc::collect(txn, &[], &[]))?;

        let snapshot = store.snapshot()?;
        let left: HashSet<Oid> = block_on(snapshot.objects())?.into_iter().collect();
        assert_eq!(left, live);
        for oid in left {
            assert!(block_on(snapshot.read(oid))?.is_some());
            assert!(block_on(snapshot.stored(oid))?.is_some());
        }
    }
    Ok(())
}

/// The ids of the objects in a pack that isn't thin.
fn pack_oids(format: ObjectFormat, data: &[u8]) -> Result<HashSet<Oid>> {
    let mut decoder = pack::PackDecoder::new(format, data, Limits::default())?;
    let mut oids = HashSet::new();
    loop {
        match decoder.step()? {
            pack::Step::Entry(entry) => oids.insert(entry.oid()),
            pack::Step::NeedBase(oid) => return Err(format!("thin pack, missing {oid}").into()),
            pack::Step::Done => return Ok(oids),
        };
    }
}

/// With `include-tag`, a pack of `main` holds the tags of a chain onto it deeper than
/// `walk::peel` follows, as git's does.
#[test]
fn include_tag_packs_what_git_does() -> Result {
    let scratch = Scratch::new()?;
    for format in FORMATS {
        let dir = new_repo(&scratch, format.name(), format, false)?;
        commit_random(&dir, 1)?;
        let mut outer = "main".to_owned();
        for depth in 0..rand::random_range(16..40) {
            let tag = format!("t{depth}");
            git(&dir, &["tag", "-am", "nested", &tag, &outer], b"")?;
            if depth > 0 {
                git(&dir, &["tag", "-d", &outer], b"")?;
            }
            outer = tag;
        }
        let main = rev_parse(&dir, "main")?;
        let outer = (format!("refs/tags/{outer}"), rev_parse(&dir, &outer)?);
        let theirs = git(
            &dir,
            &["pack-objects", "--stdout", "--revs", "--include-tag"],
            format!("{main}\n").as_bytes(),
        )?;

        let store = MemoryStore::new(format);
        let mut txn = store.begin();
        let all = git(&dir, &["pack-objects", "--stdout", "--all"], b"")?;
        block_on(pack::ingest(&mut txn, &all, Limits::default(), &[]))?;
        let updates =
            [("refs/heads/main".to_owned(), main), outer.clone()].map(|(name, oid)| RefUpdate {
                name,
                old: None,
                new: Some(oid),
            });
        assert!(block_on(txn.update_refs(&updates))?);
        block_on(txn.finish())?;
        let options = pack::PackOptions {
            tags: pack::Tags::Included,
            ..pack::PackOptions::default()
        };
        let ours = block_on(async {
            let shallow = pack::Shallow::default();
            let mut stream = pack::PackStream::new(&store, &[main], &[], &shallow, options).await?;
            let mut data = Vec::new();
            while let Some(chunk) = stream.next().await? {
                data.extend(chunk);
            }
            Ok::<_, rust_git::Error>(data)
        })?;
        let ours = pack_oids(format, &ours)?;
        assert!(ours.contains(&outer.1));
        assert_eq!(ours, pack_oids(format, &theirs)?);
    }
    Ok(())
}

/// Replaces lines `lines` of `notes`, the first always and the rest at random.
fn edit_lines(dir: &Path, lines: std::ops::Range<usize>) -> Result {
    let text = std::fs::read_to_string(dir.join("notes"))?;
    let mut notes: Vec<String> = text.lines().map(str::to_owned).collect();
    let start = lines.start;
    for (at, line) in notes.iter_mut().enumerate().skip(start).take(lines.len()) {
        if at == start || rand::random() {
            *line = format!("{:032x}", rand::random::<u128>());
        }
    }
    std::fs::write(dir.join("notes"), notes.join("\n") + "\n")?;
    Ok(())
}

fn random_file(dir: &Path, name: &str) -> Result {
    std::fs::write(dir.join(name), format!("{:x}\n", rand::random::<u128>()))?;
    Ok(())
}

fn commit_all(dir: &Path) -> Result {
    git(dir, &["add", "-A"], b"")?;
    git(dir, &["commit", "-qm", "change"], b"")?;
    Ok(())
}

/// `git merge-tree`'s tree and conflicted paths.
fn git_merge_tree(dir: &Path, ours: &str, theirs: &str) -> Result<(Oid, Vec<Vec<u8>>)> {
    let args = [
        "merge-tree",
        "--write-tree",
        "--name-only",
        "--no-messages",
        ours,
        theirs,
    ];
    let output = run_git(dir, &args, b"", &[])?;
    let mut lines = output
        .stdout
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty());
    let tree = Oid::from_hex(lines.next().ok_or("no tree")?).ok_or("tree id")?;
    Ok((tree, lines.map(<[u8]>::to_vec).collect()))
}

/// `main` and `topic`, which merge cleanly; `left` and `right`, which conflict; and `a` and
/// `b`, which have two merge bases.
fn branches_to_merge(repo: &Path) -> Result {
    let notes: Vec<String> = (0..40)
        .map(|_| format!("{:032x}", rand::random::<u128>()))
        .collect();
    std::fs::write(repo.join("notes"), notes.join("\n") + "\n")?;
    for name in ["other", "gone", "moved"] {
        random_file(repo, name)?;
    }
    commit_all(repo)?;
    git(repo, &["checkout", "-qb", "topic"], b"")?;
    edit_lines(repo, 25..40)?;
    std::fs::create_dir(repo.join("dir"))?;
    git(repo, &["mv", "moved", "dir/moved"], b"")?;
    std::fs::remove_file(repo.join("gone"))?;
    random_file(repo, "topic-new")?;
    commit_all(repo)?;
    random_file(repo, "topic-later")?;
    git(repo, &["add", "-A"], b"")?;
    let latin1 = [
        "-c",
        "i18n.commitEncoding=ISO-8859-1",
        "commit",
        "-q",
        "-F",
        "-",
    ];
    git(repo, &latin1, b"caf\xe9\n")?;
    git(repo, &["checkout", "-q", "main"], b"")?;
    edit_lines(repo, 0..15)?;
    random_file(repo, "moved")?;
    random_file(repo, "main-new")?;
    commit_all(repo)?;
    // `left` and `right` conflict in a line, and in a file one deletes and one changes.
    for (branch, line) in [("left", "left\n"), ("right", "right\n")] {
        git(repo, &["checkout", "-qb", branch, "main"], b"")?;
        let text = std::fs::read_to_string(repo.join("notes"))?;
        let mut notes: Vec<&str> = text.lines().collect();
        notes.insert(5, line.trim_end());
        std::fs::write(repo.join("notes"), notes.join("\n") + "\n")?;
        if branch == "left" {
            std::fs::remove_file(repo.join("other"))?;
        } else {
            random_file(repo, "other")?;
        }
        commit_all(repo)?;
    }
    // `a` and `b` merge each other, so they have two merge bases.
    for (branch, file) in [("a", "a-file"), ("b", "b-file")] {
        git(repo, &["checkout", "-qb", branch, "main"], b"")?;
        random_file(repo, file)?;
        commit_all(repo)?;
    }
    git(repo, &["checkout", "-q", "a"], b"")?;
    git(repo, &["merge", "-q", "--no-edit", "b"], b"")?;
    git(repo, &["checkout", "-q", "b"], b"")?;
    git(repo, &["merge", "-q", "--no-edit", "a~1"], b"")?;
    for (branch, file) in [("a", "a-file"), ("b", "b-file")] {
        git(repo, &["checkout", "-q", branch], b"")?;
        random_file(repo, file)?;
        commit_all(repo)?;
    }
    Ok(())
}

#[test]
fn merges_and_rebases_like_git() -> Result {
    for format in FORMATS {
        let scratch = Scratch::new()?;
        let repo = new_repo(&scratch, "repo", format, false)?;
        branches_to_merge(&repo)?;

        let store = MemoryStore::new(format);
        let mut txn = store.begin();
        let pack = git(&repo, &["pack-objects", "--stdout", "--all"], b"")?;
        block_on(pack::ingest(&mut txn, &pack, Limits::default(), &[]))?;
        for (ours, theirs, conflicted) in [
            ("main", "topic", false),
            ("left", "right", true),
            ("a", "b", false),
        ] {
            let (tree, paths) = git_merge_tree(&repo, ours, theirs)?;
            let labels = Labels { ours, theirs };
            let (ours, theirs) = (rev_parse(&repo, ours)?, rev_parse(&repo, theirs)?);
            let merged = block_on(merge::commits(&mut txn, ours, theirs, labels, 1000))?;
            assert_eq!(merged.tree, tree);
            let ours_paths: Vec<Vec<u8>> = merged
                .conflicts
                .into_iter()
                .map(|conflict| conflict.path)
                .collect();
            assert_eq!(ours_paths, paths);
            assert_eq!(paths.is_empty(), !conflicted);
        }
        let mut bases = block_on(merge::bases(
            &txn,
            rev_parse(&repo, "a")?,
            rev_parse(&repo, "b")?,
            1000,
        ))?;
        let listed = git(&repo, &["merge-base", "--all", "a", "b"], b"")?;
        let mut expected: Vec<Oid> = listed
            .split(|byte| *byte == b'\n')
            .filter_map(Oid::from_hex)
            .collect();
        bases.sort();
        expected.sort();
        assert_eq!((bases.len(), &bases), (2, &expected));

        let date = [("GIT_COMMITTER_DATE", "1700000000 +0100")];
        let replayed = git_env(
            &repo,
            &["replay", "--onto", "main", "main..topic"],
            b"",
            &date,
        )?;
        let replayed = String::from_utf8(replayed)?;
        let tip = replayed
            .split(' ')
            .nth(2)
            .and_then(|hex| Oid::from_hex(hex.as_bytes()))
            .ok_or("replay")?;
        let tip_body = git(&repo, &["cat-file", "commit", &tip.to_hex()], b"")?;
        let committer = Commit::parse(&tip_body).ok_or("commit")?.committer;
        let (main, topic) = (rev_parse(&repo, "main")?, rev_parse(&repo, "topic")?);
        let rebased = block_on(merge::rebase(&mut txn, main, topic, main, &committer, 1000))?;
        assert!(rebased.conflict.is_none());
        let first = rebased.picked.first().and_then(|(_, new)| *new);
        assert_eq!(first, Some(rev_parse(&repo, &format!("{tip}~1"))?));
        // `git replay` re-encodes messages to UTF-8; ours stay as they were, encoding and all.
        let last = block_on(txn.read(rebased.tip))?.ok_or("rebased tip")?.body;
        let tree = rev_parse(&repo, &format!("{tip}^{{tree}}"))?;
        assert_eq!(Commit::parse(&last).ok_or("commit")?.tree, tree);
        assert!(last.ends_with(b"\nencoding ISO-8859-1\n\ncaf\xe9\n"));
        // Picking a change the rebased branch has already leaves nothing to commit.
        let picked = block_on(merge::cherry_pick(
            &mut txn,
            topic,
            rebased.tip,
            &committer,
            1000,
        ))?;
        assert_eq!(picked, Picked::Empty);
    }
    Ok(())
}
