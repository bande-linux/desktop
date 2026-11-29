use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::thread;

/// Calls `action` on a thread of its own each time `signal` arrives.
pub fn on(signal: i32, mut action: impl FnMut() + Send + 'static) -> io::Result<()> {
    let (mut woken, wake) = UnixStream::pair()?;
    signal_hook::low_level::pipe::register(signal, wake)?;
    thread::Builder::new()
        .name("signal".to_owned())
        .spawn(move || {
            let mut byte = [0];
            while woken.read_exact(&mut byte).is_ok() {
                action();
            }
        })?;
    Ok(())
}
