//! The hash backend that cargo features pick: SHA-256, SHA-1, and SHA-1 with collision
//! detection, which object ids in SHA-1 repositories need.

use crate::{Error, ObjectFormat, Oid, Result};

/// CRC-32 as zip and git's pack indexes use it.
pub(crate) static CRC32: crc_turbo_rs::Crc<u32> =
    crc_turbo_rs::Crc::new(&crc_turbo_rs::catalogue::CRC_32_ISO_HDLC);

#[cfg(not(any(feature = "glomar", feature = "rustcrypto")))]
compile_error!("enable one hash backend: `glomar` or `rustcrypto`");

#[cfg(all(feature = "glomar", feature = "rustcrypto"))]
compile_error!(
    "enable exactly one hash backend, `glomar` or `rustcrypto`; \
     `rustcrypto` needs `default-features = false`"
);

#[cfg(feature = "rustcrypto")]
mod backend {
    use sha1::Digest as _;

    pub(crate) struct Sha1(sha1::Sha1);
    pub(crate) struct Sha256(sha2::Sha256);
    pub(crate) struct Sha1Checked(sha1_checked::Sha1);

    impl Sha1 {
        pub(super) fn new() -> Self {
            Self(sha1::Sha1::new())
        }
        pub(super) fn update(&mut self, data: &[u8]) {
            self.0.update(data);
        }
        pub(super) fn finish(self) -> Option<[u8; 20]> {
            self.0.finalize().as_slice().try_into().ok()
        }
    }

    impl Sha256 {
        pub(super) fn new() -> Self {
            Self(sha2::Sha256::new())
        }
        pub(super) fn update(&mut self, data: &[u8]) {
            self.0.update(data);
        }
        pub(super) fn finish(self) -> Option<[u8; 32]> {
            self.0.finalize().as_slice().try_into().ok()
        }
    }

    impl Sha1Checked {
        pub(super) fn new() -> Self {
            Self(sha1_checked::Sha1::new())
        }
        pub(super) fn update(&mut self, data: &[u8]) {
            self.0.update(data);
        }
        pub(super) fn finish(self) -> Option<[u8; 20]> {
            let result = self.0.try_finalize();
            if result.has_collision() {
                return None;
            }
            result.hash().as_slice().try_into().ok()
        }
    }
}

// Off beside `rustcrypto`, so that mistake fails only on the `compile_error!` above.
#[cfg(all(feature = "glomar", not(feature = "rustcrypto")))]
mod backend {
    use glomar::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY, SHA256, Sha1CheckedContext};

    pub(crate) struct Sha1(Context);
    pub(crate) struct Sha256(Context);
    pub(crate) struct Sha1Checked(Sha1CheckedContext);

    impl Sha1 {
        pub(super) fn new() -> Self {
            Self(Context::new(&SHA1_FOR_LEGACY_USE_ONLY))
        }
        pub(super) fn update(&mut self, data: &[u8]) {
            self.0.update(data);
        }
        pub(super) fn finish(self) -> Option<[u8; 20]> {
            self.0.finish().as_ref().try_into().ok()
        }
    }

    impl Sha256 {
        pub(super) fn new() -> Self {
            Self(Context::new(&SHA256))
        }
        pub(super) fn update(&mut self, data: &[u8]) {
            self.0.update(data);
        }
        pub(super) fn finish(self) -> Option<[u8; 32]> {
            self.0.finish().as_ref().try_into().ok()
        }
    }

    impl Sha1Checked {
        pub(super) const fn new() -> Self {
            Self(Sha1CheckedContext::new())
        }
        pub(super) fn update(&mut self, data: &[u8]) {
            self.0.update(data);
        }
        pub(super) fn finish(self) -> Option<[u8; 20]> {
            self.0.finish().ok()?.as_ref().try_into().ok()
        }
    }
}

/// Plain SHA-1 or SHA-256, for pack trailers and re-checking stored objects. It skips
/// collision detection: a collision there only fakes the integrity of bytes whose ids were
/// checked with it already.
pub(crate) enum Checksum {
    Sha1(backend::Sha1),
    Sha256(backend::Sha256),
}

impl std::fmt::Debug for Checksum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Checksum")
    }
}

impl Checksum {
    pub(crate) fn new(format: ObjectFormat) -> Self {
        match format {
            ObjectFormat::Sha1 => Self::Sha1(backend::Sha1::new()),
            ObjectFormat::Sha256 => Self::Sha256(backend::Sha256::new()),
        }
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        match self {
            Self::Sha1(state) => state.update(data),
            Self::Sha256(state) => state.update(data),
        }
    }

    pub(crate) fn finish(self) -> Result<Oid> {
        match self {
            Self::Sha1(state) => state.finish().map(Oid::Sha1),
            Self::Sha256(state) => state.finish().map(Oid::Sha256),
        }
        .ok_or(Error::Corrupt("hash backend returned a wrong-sized digest"))
    }
}

/// The id of the object that `parts` spell out, header included.
pub(crate) fn object_id(format: ObjectFormat, parts: &[&[u8]]) -> Result<Oid> {
    match format {
        ObjectFormat::Sha1 => {
            let mut state = backend::Sha1Checked::new();
            for part in parts {
                state.update(part);
            }
            state.finish().map(Oid::Sha1).ok_or(Error::Collision)
        }
        ObjectFormat::Sha256 => {
            let mut state = Checksum::new(format);
            for part in parts {
                state.update(part);
            }
            state.finish()
        }
    }
}
