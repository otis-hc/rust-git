use std::collections::HashSet;

use super::upload::{ShallowArgs, unique};
use super::{AGENT, Advertisement, MAX_REQUEST_IDS, find_ref, oid_field};
use crate::pack::{PackOptions, Tags};
use crate::pkt_line::{self, Packet};
use crate::refs::valid_ref_name;
use crate::server::PackRequest;
use crate::store::Store;
use crate::{Error, ObjectFormat, Oid, Result};

/// Most request bytes buffered while waiting for a whole command.
const MAX_BUFFER: usize = 8 << 20;
/// Answer bytes past which buffered commands wait for the next call.
const MAX_ANSWER: usize = 8 << 20;

/// A protocol v2 `git-upload-pack` session, answering `ls-refs` and `fetch` commands.
///
/// Send [`Advertisement::upload_pack_v2`] first, to clients that asked for version 2: with
/// the `Git-Protocol: version=2` header over smart HTTP, or `GIT_PROTOCOL` over SSH. Every
/// command is answered on its own, so smart HTTP may use a new session per request.
///
/// One request can hold thousands of `fetch` commands, each planning its own pack. Over smart
/// HTTP, stop after the first pack to bound that: git's clients send one command per request.
///
/// ```
/// # use rust_git::store::{MemoryStore, block_on};
/// # use rust_git::server::{Advertisement, CommandSession};
/// # let store = MemoryStore::new(rust_git::ObjectFormat::Sha256);
/// # let request = b"0000";
/// block_on(async {
///     let advertisement = Advertisement::load(&store).await?;
///     let mut session = CommandSession::new(&advertisement);
///     let mut response = session.receive(&store, request).await?;
///     while let Some(pack) = session.take_pack() {
///         let mut stream = pack.stream(&store).await?;
///         while let Some(chunk) = stream.next().await? {
///             response.extend(chunk);
///         }
///         response.extend(session.receive(&store, &[]).await?);
///     }
///     Ok::<_, rust_git::Error>(())
/// })?;
/// # Ok::<_, rust_git::Error>(())
/// ```
#[derive(Debug)]
pub struct CommandSession {
    advertisement: Advertisement,
    advertised: HashSet<Oid>,
    input: Vec<u8>,
    /// Bytes and packets of the unfinished command at the start of `input` already decoded.
    scanned: usize,
    packets: usize,
    finished: bool,
    pack: Option<PackRequest>,
}

impl Advertisement {
    /// The protocol v2 capability advertisement for `git-upload-pack`. Smart HTTP sends it
    /// without the `# service=` preamble.
    ///
    /// # Errors
    ///
    /// Never in practice; pkt-line framing fails only past its line length.
    pub fn upload_pack_v2(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let lines = [
            "version 2",
            AGENT,
            "ls-refs=unborn",
            "fetch=shallow wait-for-done",
            &format!("object-format={}", self.format.name()),
        ];
        for line in lines {
            pkt_line::encode(format!("{line}\n").as_bytes(), &mut out)?;
        }
        pkt_line::flush(&mut out);
        Ok(out)
    }
}

impl CommandSession {
    /// A session over what `advertisement` offers; only its refs and peeled tags may be
    /// wanted.
    #[must_use]
    pub fn new(advertisement: &Advertisement) -> Self {
        let advertisement = Advertisement {
            format: advertisement.format,
            head: advertisement.head.clone(),
            refs: advertisement.sorted_refs(),
        };
        Self {
            advertised: advertisement
                .refs
                .iter()
                .flat_map(|reference| std::iter::once(reference.oid).chain(reference.peeled))
                .collect(),
            advertisement,
            input: Vec::new(),
            scanned: 0,
            packets: 0,
            finished: false,
            pack: None,
        }
    }

    /// Whether the client ended the session with an empty request.
    #[must_use]
    pub const fn finished(&self) -> bool {
        self.finished
    }

    /// The pack a `fetch` answer ends with, to send right after the response so far.
    pub const fn take_pack(&mut self) -> Option<PackRequest> {
        self.pack.take()
    }

    /// Takes more of the requests, which may end mid-packet, and answers every whole command.
    /// Stops after one whose answer ends in a pack, or once the answer runs to megabytes:
    /// send that, then call again with no data to go on.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a malformed or unsupported request or an unadvertised want,
    /// [`Error::TooLarge`] past 65 536 ids, and backend failures.
    pub async fn receive<S: Store + Sync>(&mut self, store: &S, data: &[u8]) -> Result<Vec<u8>> {
        if self.input.len().saturating_add(data.len()) > MAX_BUFFER {
            return Err(Error::TooLarge("upload request"));
        }
        self.input.extend_from_slice(data);
        let mut input = std::mem::take(&mut self.input);
        // Where the next command starts in `input`.
        let mut start = 0;
        let mut out = Vec::new();
        'commands: while !self.finished && self.pack.is_none() && out.len() < MAX_ANSWER {
            // A command trickling in is scanned once, not again with each call.
            let command = input.get(start..).unwrap_or_default();
            let mut next = command.get(self.scanned..).unwrap_or_default();
            loop {
                match pkt_line::decode(&mut next)? {
                    None => {
                        self.scanned = command.len().saturating_sub(next.len());
                        break 'commands;
                    }
                    Some(Packet::Flush) => break,
                    Some(_) => self.packets = self.packets.saturating_add(1),
                }
                if self.packets > MAX_REQUEST_IDS {
                    return Err(Error::TooLarge("upload request ids"));
                }
            }
            let end = command.len().saturating_sub(next.len());
            let mut whole = command.get(..end).unwrap_or_default();
            let mut packets = Vec::with_capacity(self.packets);
            while let Some(packet) = pkt_line::decode(&mut whole)? {
                if packet != Packet::Flush {
                    packets.push(packet);
                }
            }
            (self.scanned, self.packets) = (0, 0);
            start = start.saturating_add(end);
            self.command(store, &packets, &mut out).await?;
        }
        input.drain(..start);
        self.input = input;
        Ok(out)
    }

    async fn command<S: Store + Sync>(
        &mut self,
        store: &S,
        packets: &[Packet<'_>],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let Some((command, rest)) = packets.split_first() else {
            self.finished = true;
            return Ok(());
        };
        let delimiter = rest
            .iter()
            .position(|packet| *packet == Packet::Delimiter)
            .unwrap_or(rest.len());
        let (capabilities, args) = rest.split_at(delimiter);
        for capability in capabilities {
            let line = capability
                .line()
                .ok_or(Error::Invalid("command capability"))?;
            if let Some(name) = line.strip_prefix(b"object-format=")
                && ObjectFormat::from_name(&String::from_utf8_lossy(name))
                    != Some(self.advertisement.format)
            {
                return Err(Error::Invalid("object format"));
            }
        }
        let mut lines = Vec::with_capacity(args.len());
        for arg in args.get(1..).unwrap_or_default() {
            lines.push(arg.line().ok_or(Error::Invalid("command argument"))?);
        }
        match command.line() {
            Some(b"command=ls-refs") => self.ls_refs(&lines, out),
            Some(b"command=fetch") => self.fetch(store, &lines, out).await,
            _ => Err(Error::Invalid("unsupported command")),
        }
    }

    fn ls_refs(&self, args: &[&[u8]], out: &mut Vec<u8>) -> Result<()> {
        let (mut symrefs, mut peel, mut unborn, mut prefixes) = (false, false, false, Vec::new());
        for arg in args {
            match *arg {
                b"symrefs" => symrefs = true,
                b"peel" => peel = true,
                b"unborn" => unborn = true,
                arg => match arg.strip_prefix(b"ref-prefix ") {
                    Some(prefix) => prefixes.push(prefix),
                    None => return Err(Error::Invalid("ls-refs argument")),
                },
            }
        }
        // A prefix extending another adds nothing, and without them the prefixes' refs
        // are disjoint runs, so each ref is visited once however many prefixes come.
        prefixes.sort_unstable();
        let mut runs: Vec<&[u8]> = Vec::new();
        for prefix in prefixes {
            if runs.last().is_none_or(|run| !prefix.starts_with(run)) {
                runs.push(prefix);
            }
        }
        if runs.is_empty() {
            runs.push(b"");
        }
        let advertisement = &self.advertisement;
        if let Some(head) = &advertisement.head
            && runs.iter().any(|run| b"HEAD".starts_with(run))
        {
            if !valid_ref_name(head) {
                return Err(Error::Invalid("advertised HEAD"));
            }
            let target = find_ref(&advertisement.refs, head);
            let id = match target {
                Some(target) => Some(target.oid.to_hex()),
                None if unborn => Some("unborn".to_owned()),
                None => None,
            };
            if let Some(id) = id {
                let symref = (symrefs || target.is_none()).then_some(head.as_str());
                let peeled = target.and_then(|target| target.peeled).filter(|_| peel);
                pkt_line::encode(ref_line(&id, "HEAD", symref, peeled).as_bytes(), out)?;
            }
        }
        let refs = &advertisement.refs;
        for run in runs {
            let start = refs.partition_point(|reference| reference.name.as_bytes() < run);
            let matching = refs
                .get(start..)
                .unwrap_or_default()
                .iter()
                .take_while(|reference| reference.name.as_bytes().starts_with(run));
            for reference in matching {
                if !valid_ref_name(&reference.name) {
                    return Err(Error::Invalid("advertised ref name"));
                }
                let peeled = reference.peeled.filter(|_| peel);
                let line = ref_line(&reference.oid.to_hex(), &reference.name, None, peeled);
                pkt_line::encode(line.as_bytes(), out)?;
            }
        }
        pkt_line::flush(out);
        Ok(())
    }

    async fn fetch<S: Store + Sync>(
        &mut self,
        store: &S,
        args: &[&[u8]],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let format = self.advertisement.format;
        let mut options = PackOptions {
            sideband: true,
            ofs_delta: false,
            ..PackOptions::default()
        };
        let (mut wants, mut haves, mut shallow) = (Vec::new(), Vec::new(), ShallowArgs::default());
        let (mut done, mut wait_for_done) = (false, false);
        for arg in args {
            match *arg {
                b"done" => done = true,
                b"thin-pack" => options.thin = true,
                b"ofs-delta" => options.ofs_delta = true,
                b"wait-for-done" => wait_for_done = true,
                b"include-tag" => options.tags = Tags::Included,
                // Progress is never sent.
                b"no-progress" => {}
                arg if arg.starts_with(b"want ") => {
                    let oid = oid_field(arg, b"want ").ok_or(Error::Invalid("want"))?;
                    if !self.advertised.contains(&oid) {
                        return Err(Error::Invalid("want of an unadvertised object"));
                    }
                    wants.push(oid);
                }
                arg if arg.starts_with(b"have ") => {
                    let oid = oid_field(arg, b"have ")
                        .filter(|oid| oid.format() == format)
                        .ok_or(Error::Invalid("have"))?;
                    haves.push(oid);
                }
                arg if shallow.parse(arg)? => {}
                _ => return Err(Error::Invalid("unsupported fetch argument")),
            }
        }
        if wants.is_empty() {
            return Err(Error::Invalid("fetch without wants"));
        }
        let mut common = Vec::new();
        for oid in unique(haves) {
            if store.info(oid).await?.is_some() {
                common.push(oid);
            }
        }
        if !done {
            // Any common commit is taken as enough; clients send their newest first.
            let ready = !wait_for_done && !common.is_empty();
            pkt_line::encode(b"acknowledgments\n", out)?;
            if common.is_empty() {
                pkt_line::encode(b"NAK\n", out)?;
            }
            for oid in &common {
                pkt_line::encode(format!("ACK {oid}\n").as_bytes(), out)?;
            }
            if !ready {
                pkt_line::flush(out);
                return Ok(());
            }
            pkt_line::encode(b"ready\n", out)?;
            pkt_line::delimiter(out);
        }
        let refs = &self.advertisement.refs;
        let update = shallow.update(store, &wants, refs, options.limit).await?;
        if shallow.any() {
            pkt_line::encode(b"shallow-info\n", out)?;
            update.encode(out)?;
            pkt_line::delimiter(out);
        }
        pkt_line::encode(b"packfile\n", out)?;
        wants.extend(update.wants);
        self.pack = Some(PackRequest {
            wants: unique(wants),
            common,
            shallow: update.cut,
            options,
        });
        Ok(())
    }
}

fn ref_line(id: &str, name: &str, symref: Option<&str>, peeled: Option<Oid>) -> String {
    let symref = symref.map(|target| format!(" symref-target:{target}"));
    let peeled = peeled.map(|peeled| format!(" peeled:{peeled}"));
    format!(
        "{id} {name}{}{}\n",
        symref.unwrap_or_default(),
        peeled.unwrap_or_default()
    )
}
