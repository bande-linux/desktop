use std::fs;
use std::io;
use std::path::PathBuf;

use bande_l10n::tr;

const HOMES: &str = "bande/agent-homes";

fn folder_name(agent: &str) -> String {
    agent
        .bytes()
        .enumerate()
        .map(|(index, byte)| match byte {
            b'.' if index == 0 => "%2E".to_owned(),
            byte if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b' ') => {
                char::from(byte).to_string()
            }
            byte => format!("%{byte:02X}"),
        })
        .collect()
}

/// The private home a sandboxed agent keeps between runs.
pub fn of(agent: &str) -> Result<PathBuf, String> {
    bande_xdg::data_home()
        .map(|data| data.join(HOMES).join(folder_name(agent)))
        .ok_or_else(|| tr!("Your home folder is not known."))
}

/// Deletes the agent's home, so that another agent given the same name later starts without it.
/// A link in its place is removed itself, never followed.
pub fn forget(agent: &str) -> Result<(), String> {
    let home = of(agent)?;
    let refused = |error: io::Error| {
        tr!(
            "The agent’s home cannot be removed: {error}",
            error = error.to_string()
        )
    };
    if let Some(homes) = home.parent() {
        match fs::symlink_metadata(homes) {
            Ok(found) if found.is_dir() => {}
            Ok(_) => {
                return Err(refused(io::Error::other(format!(
                    "{} is not a folder",
                    homes.display()
                ))));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(refused(error)),
        }
    }
    let removed = match fs::symlink_metadata(&home) {
        Ok(found) if found.is_dir() => fs::remove_dir_all(&home),
        Ok(_) => fs::remove_file(&home),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    };
    removed.map_err(refused)
}
