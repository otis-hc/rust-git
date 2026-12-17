# Rust git

[![docs.rs](https://img.shields.io/docsrs/rust-git)](https://docs.rs/rust-git)
[![MSRV](https://img.shields.io/crates/msrv/rust-git)](https://crates.io/crates/rust-git)
[![License](https://img.shields.io/crates/l/rust-git)](https://crates.io/crates/rust-git)

Git in pure Rust, for servers and clients: objects, packs, the smart protocol,
history, diffs, blame, archives, merges, rebases and garbage collection. It
doesn't open sockets or touch the file system. You move the bytes, and it keeps
the repository in a storage backend you provide. Both SHA-1 and SHA-256
repositories work, and `unsafe` is forbidden.

It's tested against the `git` binary. `git` pushes to and clones from its
server, its client fetches from and pushes to `git`, `git apply` takes its
patches, and `git blame`, `git archive`, `git merge-tree` and `git replay` agree
with its blame, archives, merges and rebases.

## Serving

Every handler is a function from request bytes to response bytes. Smart HTTP
needs three of them:

```rust
use rust_git::server::{Advertisement, PushRequest, UploadSession, receive};
use rust_git::store::{MemoryStore, block_on};
use rust_git::{Limits, Result};

/// `GET /info/refs?service=git-upload-pack`
fn info_refs(store: &MemoryStore) -> Result<Vec<u8>> {
    block_on(async { Advertisement::load(store).await?.upload_pack(true) })
}

/// `POST /git-upload-pack`: one round of negotiation, then the pack.
fn upload_pack(store: &MemoryStore, body: &[u8]) -> Result<Vec<u8>> {
    block_on(async {
        let advertisement = Advertisement::load(store).await?;
        let mut session = UploadSession::new(&advertisement);
        let mut response = session.receive(store, body).await?;
        if let Some(request) = session.take_pack() {
            let mut pack = request.stream(store).await?;
            // 64 KiB at a time: send each chunk as it comes instead.
            while let Some(chunk) = pack.next().await? {
                response.extend(chunk);
            }
        }
        Ok(response)
    })
}

/// `POST /git-receive-pack`: verifies the pack, then moves the refs atomically.
fn receive_pack(store: &MemoryStore, body: &[u8]) -> Result<Vec<u8>> {
    let request = PushRequest::parse(body)?;
    block_on(receive(store.begin(), &request, Limits::default()))?.encode()
}
```

`git` gzips large request bodies, which `server::gunzip` inflates with a
size limit. Over SSH, pass `false` to the advertisements and keep one
`UploadSession` for the whole connection.

That's protocol v0 and v1. For clients that ask for v2, with the
`Git-Protocol: version=2` header or `GIT_PROTOCOL` over SSH, send
`Advertisement::upload_pack_v2` and answer with a `CommandSession`. Shallow
clones work in every version.

## Fetching and pushing

The client builds requests and reads responses. Here `post` stands for
whatever carries a request to the remote and returns its response:

```rust
use rust_git::client::{FetchResponse, Push, Remote, fetch_request};
use rust_git::refs::{RefUpdate, Report};
use rust_git::store::{MemoryStore, Transaction, block_on};
use rust_git::{Limits, Oid, Result, pack};

/// Fetches `main` from a remote whose `info/refs` returned `advertised`.
fn fetch(
    store: &MemoryStore,
    advertised: &[u8],
    post: impl FnOnce(&[u8]) -> Result<Vec<u8>>,
) -> Result<Option<Oid>> {
    let remote = Remote::parse(advertised)?;
    let Some(main) = remote.get("refs/heads/main") else {
        return Ok(None);
    };
    let Some(request) = fetch_request(&remote, &[main], &[], &[], None)? else {
        return Ok(Some(main));
    };
    let mut response = FetchResponse::new(&remote);
    let mut received = Vec::new();
    // Response chunks can be fed in as they arrive.
    response.receive(&post(&request)?, &mut received)?;
    response.finish()?;

    let mut txn = store.begin();
    block_on(pack::ingest(&mut txn, &received, Limits::default(), &[]))?;
    block_on(txn.finish())?;
    Ok(Some(main))
}

/// Pushes `updates` to a remote whose receive-pack `info/refs` returned `advertised`, and
/// returns whether it took every one.
fn push(
    store: &MemoryStore,
    advertised: &[u8],
    updates: &[RefUpdate],
    post: impl FnOnce(&[u8]) -> Result<Vec<u8>>,
) -> Result<bool> {
    let remote = Remote::parse(advertised)?;
    let request = block_on(async {
        let push = Push::new(store, &remote, updates, &[]).await?;
        let mut request = push.commands;
        if let Some(mut pack) = push.pack {
            while let Some(chunk) = pack.next().await? {
                request.extend(chunk);
            }
        }
        Ok::<_, rust_git::Error>(request)
    })?;
    Ok(Report::parse(&post(&request)?)?.confirms(updates))
}
```

`client::local_haves` lists what to offer as haves, so a fetch only gets
what's new. A shallow fetch passes a `pack::Deepen` and the local shallow
commits, and `FetchResponse::update_shallow` tells which those are afterwards.

## Storage

A repository is anything that implements `store::Store` to read and
`store::Transaction` to change. Both traits are async, so a backend can sit on
a network database. A synchronous backend implements `BlockingStore` and
`BlockingTransaction` instead and gets the async traits for free, and
`store::block_on` runs any operation from synchronous code. A backend needs
only a handful of methods: `head`, `refs`, `info` and `read` to read, and
`insert`, `update_refs`, `set_head` and `finish` to write. Two optional ones
make it faster: `stored` lets packs copy the bytes it keeps without
recompressing them, so it must check them first, and `commit` lets history
walks use a commit index.
Garbage collection needs two more, `objects` and `remove_objects`.

Two backends come with the crate:

- `MemoryStore`, for tests and short-lived clones.
- `TachyonStore`, behind the `tachyon-db` feature, keeps any number of
  repositories in one [tachyon-db](https://crates.io/crates/tachyon-db) file.
  It stores pushed deltas as they arrive, as long as their chains stay short,
  indexes commits with generation numbers and with the objects each adds to
  its first parent, so clones skip walking trees. It checks every object's
  hash when it's read, and a CRC-32 of the bytes packs copy, as git does.

## History, diffs and more

| Module | What's in it |
|---|---|
| `walk` | Revision and path lookup, reachability, ancestry, ahead/behind counts, a log that can follow one path |
| `diff` | Myers line diffs, tree diffs with exact rename detection, and patches `git apply` accepts |
| `blame` | Which commit last changed each line, along first parents |
| `archive` | Zip, tar and tar.gz of a tree, streamed, with the exact size up front for zip and tar |
| `merge` | Merge bases, three-way merges of commits, trees and lines with conflict markers, cherry-picks and rebases |
| `gc` | The objects refs reach, and removing the rest, stopping at any missing object |
| `signed` | The signed payload and signature of a commit or tag (OpenPGP, SSH or X.509), for your verifier |
| `object`, `pack`, `delta`, `pkt_line` | The formats underneath, for anything the modules above don't cover |

Everything a peer sends is bounded by `Limits`: object count, object size,
total inflated size and delta depth. They bound one pack, not how many arrive
at once, so a server should cap that too; `Limits` says what memory a pack
takes. Peer-caused errors are separate from
backend failures (`Error::is_peer_fault`), so a server can tell a bad request
from a broken disk.

## Not included

There's no transport, working tree or index: merges and rebases write trees
and commits, and conflicts come back as data, for you to show or resolve.
Renames are found only when a file moves unchanged, so a file moved and changed
on one side and changed on the other conflicts.

## Configuration

Hashing comes from exactly one of two backends, picked with a feature. Enabling
both is a compile error, so `rustcrypto` takes `default-features = false`:

| Feature | Hashing |
|---|---|
| `glomar` (default) | [glomar](https://crates.io/crates/glomar), pure Rust |
| `rustcrypto` | The RustCrypto `sha1` and `sha2` crates |

SHA-1 object ids are always computed with collision detection, as `git` does,
and an object built to collide is rejected. Objects already stored are
re-checked on read with plain SHA-1, since nothing gets in without passing
collision detection. That comes from glomar, or from
[`sha1-checked`](https://crates.io/crates/sha1-checked) with `rustcrypto`.

## License

Licensed under either [0BSD](https://opensource.org/license/0bsd) or
[Apache-2.0](https://opensource.org/license/apache-2-0), at your option. Unless
you explicitly state otherwise, any contribution intentionally submitted for
inclusion in this crate shall be licensed as above, without any additional
terms or conditions.
