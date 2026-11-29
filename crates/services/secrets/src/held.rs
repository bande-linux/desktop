use oo7::Secret;
use rustix::mm::mlock;
use zeroize::Zeroize;

/// A password kept in memory that is never swapped out and is zeroed when dropped.
pub struct Held {
    bytes: Box<[u8]>,
}

impl Held {
    pub fn new(secret: &Secret) -> Self {
        let bytes = Box::<[u8]>::from(secret.as_bytes());
        // SAFETY: the pointer and length describe the boxed bytes. Their pages stay locked for the
        // life of the process: locks are per page and not counted, so unlocking one password's
        // pages could unlock another's that shares them.
        if let Err(error) = unsafe { mlock(bytes.as_ptr().cast_mut().cast(), bytes.len()) } {
            tracing::warn!("cannot keep the login password out of swap: {error}");
        }
        Self { bytes }
    }

    pub fn secret(&self) -> Secret {
        Secret::blob(&self.bytes)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.bytes.zeroize();
    }
}
