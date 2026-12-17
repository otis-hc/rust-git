//! rust-git against the `git` binary, side by side, on one random repository.
//!
//! Each group times the same task both ways, each on disk in the same temporary directory:
//! `git` on a gc'd bare repository, rust-git on a [`TachyonStore`], which keeps the deltas
//! it was pushed so it serves them as git does. Every rust-git call reads a fresh snapshot,
//! as a server request would; `git` runs as a process per call, so its numbers include
//! spawning it.
//!
//! `cargo bench --features tachyon-db --bench vs_git [-- <group>]`

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use criterion::{BatchSize, Criterion};
use rust_git::archive::{Archive, ArchiveFormat, ArchiveOptions};
use rust_git::blame::blame;
use rust_git::client::{Push, Remote, fetch_request};
use rust_git::object::{Commit, TreeMode};
use rust_git::refs::RefUpdate;
use rust_git::server::{Advertisement, PushRequest, UploadSession, receive};
use rust_git::store::{Store, TachyonStore, Transaction, block_on};
use rust_git::walk::Log;
use rust_git::{Error, Limits, ObjectFormat, Oid, diff, pack};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const FORMAT: ObjectFormat = ObjectFormat::Sha1;
const COMMITS: usize = 1000;
const FILES: usize = 200;
const LINES: usize = 100;
/// The file `log_path` follows and `blame` blames, changed in about a quarter of the commits.
const NOTES: &str = "notes";
/// How far back `fetch` has and `diff` diffs from.
const BEHIND: &str = "main~50";

/// A scratch directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self> {
        let name = format!("rust-git-bench-{:016x}", rand::random::<u64>());
        let path = std::env::temp_dir().join(name);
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
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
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

fn oids(listing: &[u8]) -> Vec<Oid> {
    listing
        .split(|byte| *byte == b'\n')
        .filter_map(Oid::from_hex)
        .collect()
}

fn random_lines(count: usize) -> Vec<String> {
    (0..count)
        .map(|_| format!("{:032x}", rand::random::<u128>()))
        .collect()
}

/// Drops about a tenth of the lines and inserts a few new ones, as an edit would.
fn edit(lines: &mut Vec<String>) {
    lines.retain(|_| rand::random_ratio(9, 10));
    for line in random_lines(rand::random_range(1..10)) {
        lines.insert(rand::random_range(0..=lines.len()), line);
    }
}

fn file_command(out: &mut String, path: &str, lines: &[String]) -> Result {
    let body = lines.join("\n");
    writeln!(out, "M 100644 inline {path}\ndata {}\n{body}", body.len())?;
    Ok(())
}

/// A `git fast-import` stream of `COMMITS` linear commits over `FILES` text files in a few
/// directories, each commit editing a few of them.
fn history() -> Result<String> {
    let mut files: Vec<(String, Vec<String>)> = (0..FILES)
        .map(|_| {
            let path = format!(
                "src/{:x}/{:016x}.txt",
                rand::random_range(0..10),
                rand::random::<u64>()
            );
            (path, random_lines(LINES))
        })
        .collect();
    let mut notes = random_lines(LINES);
    let mut out = String::new();
    let times = (1_700_000_000_u64..).step_by(60).take(COMMITS);
    for (index, time) in times.enumerate() {
        let first = index == 0;
        writeln!(
            out,
            "commit refs/heads/main\ncommitter C O Mitter <committer@example.com> {time} +0000\ndata 7\nchange"
        )?;
        for (path, lines) in &mut files {
            if first || rand::random_ratio(3, 200) {
                edit(lines);
                file_command(&mut out, path, lines)?;
            }
        }
        if first || rand::random_ratio(1, 4) {
            edit(&mut notes);
            file_command(&mut out, NOTES, &notes)?;
        }
    }
    Ok(out)
}

/// An empty repository in a new database file at `path`.
fn tachyon(path: &Path) -> Result<TachyonStore> {
    let db = tachyon_db::Db::open(path, tachyon_db::Options::default())?;
    let tx = db.begin_write()?;
    TachyonStore::create(&tx, 1, FORMAT)?;
    tx.commit()?;
    Ok(TachyonStore::open(&db, 1)?.ok_or("repository missing")?)
}

/// The same history twice: in a gc'd bare repository for `git`, and in a store for rust-git.
struct Fixture {
    dir: Scratch,
    store: TachyonStore,
    /// The full pack of `main`, as `git pack-objects` writes it.
    pack: Vec<u8>,
    main: Oid,
    behind: Oid,
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = Scratch::new()?;
        let repo = &dir.0.join("git");
        let format = format!("--object-format={}", FORMAT.name());
        git(&dir.0, &["init", "-q", "--bare", &format, "git"], b"")?;
        git(repo, &["fast-import", "--quiet"], history()?.as_bytes())?;
        git(repo, &["symbolic-ref", "HEAD", "refs/heads/main"], b"")?;
        git(repo, &["gc", "-q"], b"")?;
        let pack = git(
            repo,
            &["pack-objects", "-q", "--revs", "--stdout"],
            b"main\n",
        )?;
        let (main, behind) = (rev_parse(repo, "main")?, rev_parse(repo, BEHIND)?);

        let store = tachyon(&dir.0.join("rust-git.db"))?;
        let mut txn = store.begin()?;
        block_on(pack::ingest(&mut txn, &pack, Limits::default(), &[]))?;
        let update = RefUpdate {
            name: "refs/heads/main".into(),
            old: None,
            new: Some(main),
        };
        if !block_on(txn.update_refs(&[update]))? {
            return Err("main moved".into());
        }
        block_on(txn.finish())?;
        Ok(Self {
            dir,
            store,
            pack,
            main,
            behind,
        })
    }

    fn git(&self) -> PathBuf {
        self.dir.0.join("git")
    }

    fn tree(&self, commit: Oid) -> Result<Oid> {
        let object = block_on(self.store.snapshot()?.read(commit))?.ok_or("commit missing")?;
        Ok(Commit::parse(&object.body).ok_or("corrupt commit")?.tree)
    }
}

/// What `upload-pack` answers to a request for `main` with `haves`.
fn upload_pack(c: &mut Criterion, name: &str, fixture: &Fixture, haves: &[Oid]) -> Result {
    let ours = {
        let advertisement =
            block_on(Advertisement::load(&fixture.store.snapshot()?))?.upload_pack(false)?;
        fetch_request(
            &Remote::parse(&advertisement)?,
            &[fixture.main],
            haves,
            &[],
            None,
        )?
        .ok_or("nothing to fetch")?
    };
    let theirs = {
        let advertisement = git(
            &fixture.git(),
            &["upload-pack", "--stateless-rpc", "--advertise-refs", "."],
            b"",
        )?;
        fetch_request(
            &Remote::parse(&advertisement)?,
            &[fixture.main],
            haves,
            &[],
            None,
        )?
        .ok_or("nothing to fetch")?
    };
    let serve = || {
        let store = &fixture.store.snapshot()?;
        block_on(async {
            let advertisement = Advertisement::load(store).await?;
            let mut session = UploadSession::new(&advertisement);
            let mut response = session.receive(store, &ours).await?;
            let request = session.take_pack().ok_or(Error::Invalid("no pack"))?;
            let mut pack = request.stream(store).await?;
            while let Some(chunk) = pack.next().await? {
                response.extend(chunk);
            }
            Ok::<_, Error>(response)
        })
    };
    let git_serve = || {
        git(
            &fixture.git(),
            &["upload-pack", "--stateless-rpc", "."],
            &theirs,
        )
    };
    serve()?;
    git_serve()?;

    c.benchmark_group(name)
        .bench_function("rust-git", |b| b.iter(serve))
        .bench_function("git", |b| b.iter(git_serve));
    Ok(())
}

/// Receiving all of `main` into an empty repository.
fn push(c: &mut Criterion, fixture: &Fixture) -> Result {
    let fresh_repo = || -> Result<Scratch> {
        let repo = Scratch::new()?;
        git(&repo.0, &["init", "-q", "--bare", "."], b"")?;
        Ok(repo)
    };
    let empty = fresh_repo()?;
    let advertisement = git(
        &empty.0,
        &["receive-pack", "--stateless-rpc", "--advertise-refs", "."],
        b"",
    )?;
    let update = RefUpdate {
        name: "refs/heads/main".into(),
        old: None,
        new: Some(fixture.main),
    };
    let remote = Remote::parse(&advertisement)?;
    // git's own pack, with its deltas, as a git client would push.
    let snapshot = &fixture.store.snapshot()?;
    let mut request = block_on(Push::new(snapshot, &remote, &[update], &[]))?.commands;
    request.extend_from_slice(&fixture.pack);
    let parsed = PushRequest::parse(&request)?;

    let fresh_store = || -> Result<(Scratch, TachyonStore)> {
        let dir = Scratch::new()?;
        let store = tachyon(&dir.0.join("rust-git.db"))?;
        Ok((dir, store))
    };
    let serve = |(dir, store): (Scratch, TachyonStore)| -> Result<_> {
        let report = block_on(receive(store.begin()?, &parsed, Limits::default()))?;
        Ok((report, dir))
    };
    let git_serve =
        |repo: &Scratch| git(&repo.0, &["receive-pack", "--stateless-rpc", "."], &request);
    if !serve(fresh_store()?)?.0.is_ok() {
        return Err("rust-git refused the push".into());
    }
    git_serve(&fresh_repo()?)?;

    c.benchmark_group("push")
        .bench_function("rust-git", |b| {
            b.iter_batched(
                fresh_store,
                |fresh| fresh.and_then(serve),
                BatchSize::PerIteration,
            );
        })
        .bench_function("git", |b| {
            b.iter_batched(
                fresh_repo,
                |repo| repo.and_then(|repo| Ok((git_serve(&repo)?, repo))),
                BatchSize::PerIteration,
            );
        });
    Ok(())
}

/// Every commit of `main`, newest first, optionally only those changing `path`.
fn log(c: &mut Criterion, name: &str, fixture: &Fixture, path: Option<&str>) -> Result {
    let walk = || {
        let store = &fixture.store.snapshot()?;
        block_on(async {
            let mut log = Log::new(store, &[fixture.main]).await?;
            if let Some(path) = path {
                log = log.path(path);
            }
            let mut commits = Vec::new();
            while let Some((oid, _)) = log.next(store).await? {
                commits.push(oid);
            }
            Ok::<_, Error>(commits)
        })
    };
    let mut args = vec!["rev-list", "main"];
    if let Some(path) = path {
        args.extend(["--", path]);
    }
    let git_walk = || git(&fixture.git(), &args, b"");
    if walk()? != oids(&git_walk()?) {
        return Err(format!("{name}: rust-git and git disagree").into());
    }

    c.benchmark_group(name)
        .bench_function("rust-git", |b| b.iter(walk))
        .bench_function("git", |b| b.iter(git_walk));
    Ok(())
}

/// The patch from `BEHIND` to `main`.
fn diff(c: &mut Criterion, fixture: &Fixture) -> Result {
    let (old, new) = (fixture.tree(fixture.behind)?, fixture.tree(fixture.main)?);
    let patch = || {
        let store = &fixture.store.snapshot()?;
        let body = |side: Option<(Oid, TreeMode)>| async move {
            Ok::<_, Error>(match side {
                Some((oid, _)) => store.read(oid).await?.ok_or(Error::Missing(oid))?.body,
                None => Vec::new(),
            })
        };
        block_on(async {
            let mut patch = Vec::new();
            for change in diff::trees(store, Some(old), Some(new), 100_000).await? {
                let (old, new) = (body(change.old).await?, body(change.new).await?);
                patch.extend(diff::patch(&change, &old, &new, 3));
            }
            Ok::<_, Error>(patch)
        })
    };
    let git_patch = || {
        git(
            &fixture.git(),
            &["diff-tree", "-r", "-p", BEHIND, "main"],
            b"",
        )
    };
    patch()?;
    git_patch()?;

    c.benchmark_group("diff")
        .bench_function("rust-git", |b| b.iter(patch))
        .bench_function("git", |b| b.iter(git_patch));
    Ok(())
}

fn blame_notes(c: &mut Criterion, fixture: &Fixture) -> Result {
    let ours = || {
        block_on(blame(
            &fixture.store.snapshot()?,
            fixture.main,
            NOTES,
            COMMITS,
        ))
    };
    let args = [
        "blame",
        "--first-parent",
        "--porcelain",
        "main",
        "--",
        NOTES,
    ];
    let theirs = || git(&fixture.git(), &args, b"");
    ours()?.ok_or("notes missing")?;
    theirs()?;

    c.benchmark_group("blame")
        .bench_function("rust-git", |b| b.iter(ours))
        .bench_function("git", |b| b.iter(theirs));
    Ok(())
}

/// A tar of `main`'s tree.
fn archive(c: &mut Criterion, fixture: &Fixture) -> Result {
    let tree = fixture.tree(fixture.main)?;
    let ours = || {
        let store = &fixture.store.snapshot()?;
        block_on(async {
            let options = ArchiveOptions::new(ArchiveFormat::Tar);
            let mut archive = Archive::new(store, tree, options).await?;
            let mut bytes = Vec::new();
            while let Some(chunk) = archive.next().await? {
                bytes.extend(chunk);
            }
            Ok::<_, Error>(bytes)
        })
    };
    let theirs = || git(&fixture.git(), &["archive", "--format=tar", "main"], b"");
    ours()?;
    theirs()?;

    c.benchmark_group("archive")
        .bench_function("rust-git", |b| b.iter(ours))
        .bench_function("git", |b| b.iter(theirs));
    Ok(())
}

fn main() -> Result {
    let fixture = &Fixture::new()?;
    let c = Criterion::default().sample_size(20).configure_from_args();
    run(c, fixture)
}

fn run(mut c: Criterion, fixture: &Fixture) -> Result {
    upload_pack(&mut c, "clone", fixture, &[])?;
    upload_pack(&mut c, "fetch", fixture, &[fixture.behind])?;
    push(&mut c, fixture)?;
    log(&mut c, "log", fixture, None)?;
    log(&mut c, "log_path", fixture, Some(NOTES))?;
    diff(&mut c, fixture)?;
    blame_notes(&mut c, fixture)?;
    archive(&mut c, fixture)?;
    c.final_summary();
    Ok(())
}
