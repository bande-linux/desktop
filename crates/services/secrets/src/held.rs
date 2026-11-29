use oo7::Secret;
use rustix::mm::{mlock, munlock};
use zeroize::Zeroize;

/// A password kept in memory that is never swapped out and is zeroed when dropped.
pub struct Held {
    bytes: Box<[u8]>,
    locked: bool,
}

impl Held {
    pub fn new(secret: &Secret) -> Self {
        let bytes = Box::<[u8]>::from(secret.as_bytes());
        // SAFETY: the pointer and length describe the boxed bytes, which stay at this address
        // until drop zeroes and unlocks them.
        let locked = match unsafe { mlock(bytes.as_ptr().cast_mut().cast(), bytes.len()) } {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!("cannot keep the login password out of swap: {error}");
                false
            }
        };
        Self { bytes, locked }
    }

    pub fn secret(&self) -> Secret {
        Secret::blob(&self.bytes)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.bytes.zeroize();
        if !self.locked {
            return;
        }
        let (address, length) = (self.bytes.as_ptr().cast_mut().cast(), self.bytes.len());
        // SAFETY: the same address and length were locked in new and are still allocated.
        let unlocked = unsafe { munlock(address, length) };
        if let Err(error) = unlocked {
            tracing::debug!("cannot unlock the login password's memory: {error}");
        }
    }
}
