//! The signed part of commits and annotated tags, for checking with OpenPGP, SSH or X.509
//! tools.
//!
//! This finds what was signed and the signature; verifying it is left to the caller.

use crate::ObjectFormat;
use crate::object::{Commit, Identity, Tag};

/// Which tool made a signature, by its armor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignatureKind {
    /// `gpg` and other OpenPGP tools.
    OpenPgp,
    /// `ssh-keygen -Y sign`.
    Ssh,
    /// `gpgsm` and other S/MIME tools.
    X509,
}

impl SignatureKind {
    const ALL: [(&'static str, Self); 4] = [
        ("-----BEGIN PGP SIGNATURE-----", Self::OpenPgp),
        ("-----BEGIN PGP MESSAGE-----", Self::OpenPgp),
        ("-----BEGIN SSH SIGNATURE-----", Self::Ssh),
        ("-----BEGIN SIGNED MESSAGE-----", Self::X509),
    ];

    fn of(armor: &[u8]) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(begin, _)| armor.starts_with(begin.as_bytes()))
            .map(|(_, kind)| *kind)
    }
}

/// A signed object, split as Git splits it to verify.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Signed {
    /// The exact bytes the signature covers.
    pub payload: Vec<u8>,
    /// The armored signature.
    pub signature: String,
    /// Which tool made it.
    pub kind: SignatureKind,
    /// Who the object says signed it: the committer or tagger.
    pub signer: Option<Identity>,
}

/// The signature of a commit's body, from its `gpgsig` header, or `gpgsig-sha256` in a
/// SHA-256 repository. As in Git, neither header is part of the payload.
///
/// # Example
///
/// ```
/// use rust_git::ObjectFormat;
/// use rust_git::signed::{SignatureKind, commit};
///
/// let body = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
///     author A <a@example.com> 0 +0000\n\
///     committer C <c@example.com> 0 +0000\n\
///     gpgsig -----BEGIN SSH SIGNATURE-----\n \n -----END SSH SIGNATURE-----\n\
///     \n\
///     message\n";
/// let signed = commit(ObjectFormat::Sha1, body).unwrap();
/// assert_eq!(signed.kind, SignatureKind::Ssh);
/// assert!(!signed.payload.windows(6).any(|window| window == b"gpgsig"));
/// assert_eq!(signed.signer.unwrap().email, "c@example.com");
/// ```
#[must_use]
pub fn commit(format: ObjectFormat, body: &[u8]) -> Option<Signed> {
    let (own, other): (&[u8], &[u8]) = match format {
        ObjectFormat::Sha1 => (b"gpgsig ", b"gpgsig-sha256 "),
        ObjectFormat::Sha256 => (b"gpgsig-sha256 ", b"gpgsig "),
    };
    let end = body
        .windows(2)
        .position(|window| window == b"\n\n")
        .map_or(body.len(), |at| at.saturating_add(1));
    let (header, message) = body.split_at_checked(end)?;
    let mut payload = Vec::with_capacity(body.len());
    let mut signature = Vec::new();
    // Whose signature continuation lines belong to: ours, the other format's, or none.
    let mut in_signature = None;
    for line in header.split_inclusive(|byte| *byte == b'\n') {
        if let Some(first) = line.strip_prefix(own) {
            in_signature = Some(true);
            signature.extend_from_slice(first);
        } else if line.starts_with(other) {
            in_signature = Some(false);
        } else if let Some(ours) = in_signature.filter(|_| line.starts_with(b" ")) {
            if ours {
                signature.extend_from_slice(line.get(1..)?);
            }
        } else {
            in_signature = None;
            payload.extend_from_slice(line);
        }
    }
    payload.extend_from_slice(message);
    let kind = SignatureKind::of(&signature)?;
    Some(Signed {
        signer: Commit::parse(&payload).map(|commit| commit.committer),
        signature: String::from_utf8(signature).ok()?,
        kind,
        payload,
    })
}

/// The signature at the end of an annotated tag's message: everything from the last line
/// that opens an armor.
///
/// # Example
///
/// ```
/// use rust_git::signed::tag;
///
/// let body = b"object 4b825dc642cb6eb9a060e54bf8d69288fbee4904\ntype tree\ntag v1\n\
///     tagger T <t@example.com> 0 +0000\n\nrelease\n\
///     -----BEGIN PGP SIGNATURE-----\n\n-----END PGP SIGNATURE-----\n";
/// let signed = tag(body).unwrap();
/// assert!(signed.payload.ends_with(b"release\n"));
/// assert!(signed.signature.starts_with("-----BEGIN PGP SIGNATURE-----"));
/// ```
#[must_use]
pub fn tag(body: &[u8]) -> Option<Signed> {
    let mut start = None;
    let mut at = 0usize;
    for line in body.split_inclusive(|byte| *byte == b'\n') {
        if SignatureKind::of(line).is_some() {
            start = Some(at);
        }
        at = at.saturating_add(line.len());
    }
    let (payload, signature) = body.split_at_checked(start?)?;
    Some(Signed {
        kind: SignatureKind::of(signature)?,
        signature: String::from_utf8(signature.to_vec()).ok()?,
        signer: Tag::parse(payload).and_then(|tag| tag.tagger),
        payload: payload.to_vec(),
    })
}
