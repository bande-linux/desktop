use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use bande_l10n::tr;

const DEFAULT_PORT: u16 = 443;
const LOCALHOST: &str = "localhost";

/// The host and port an agent's model is on, the only place the sandbox reaches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
    pub name: String,
    pub port: u16,
}

impl Host {
    /// The host as the person typed it, such as `localhost:11434`, `example.org` (port 443) or
    /// `[::1]:8080`; none when empty.
    pub fn parse(text: &str) -> Result<Option<Self>, String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        let invalid = || {
            tr!(
                "“{host}” is not a host. Type the host its model is on, such as localhost:11434.",
                host = text.to_owned()
            )
        };
        let (name, port) = match text.strip_prefix('[') {
            Some(bracketed) => {
                let (name, rest) = bracketed.split_once(']').ok_or_else(invalid)?;
                match rest.strip_prefix(':') {
                    Some(port) => (name, port.parse().map_err(|_| invalid())?),
                    None if rest.is_empty() => (name, DEFAULT_PORT),
                    None => return Err(invalid()),
                }
            }
            None => match text.rsplit_once(':') {
                Some((name, port)) if !name.contains(':') => {
                    (name, port.parse().map_err(|_| invalid())?)
                }
                _ => (text, DEFAULT_PORT),
            },
        };
        if port == 0 {
            return Err(invalid());
        }
        let named = name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '-'));
        let numeric = name
            .trim_end_matches('.')
            .rsplit('.')
            .next()
            .is_some_and(|label| {
                !label.is_empty()
                    && (label.bytes().all(|byte| byte.is_ascii_digit())
                        || label.to_ascii_lowercase().starts_with("0x"))
            });
        let address = || {
            tr!(
                "{host} is an address. Type the name of the host its model is on, or localhost for this computer.",
                host = name.to_owned()
            )
        };
        match name.parse::<IpAddr>() {
            Ok(ip) if !ip.is_loopback() => Err(address()),
            Ok(_) => Ok(Some(Self {
                name: name.to_owned(),
                port,
            })),
            Err(_) if numeric => Err(address()),
            Err(_) if named && !name.is_empty() => Ok(Some(Self {
                name: name.to_ascii_lowercase(),
                port,
            })),
            Err(_) => Err(invalid()),
        }
    }

    /// Where the agent connects to inside the sandbox.
    pub fn inside(&self) -> SocketAddr {
        let address = self
            .name
            .parse::<IpAddr>()
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        SocketAddr::new(address, self.port)
    }

    /// The made-up `hosts` file of the sandbox, which names the model's host as itself.
    pub fn hosts(host: Option<&Self>) -> String {
        let mut hosts = format!("127.0.0.1 {LOCALHOST}\n");
        if let Some(host) = host
            && host.name.parse::<IpAddr>().is_err()
            && host.name != LOCALHOST
        {
            hosts.push_str(&format!("127.0.0.1 {}\n", host.name));
        }
        hosts
    }
}

impl fmt::Display for Host {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name.contains(':') {
            true => write!(formatter, "[{}]:{}", self.name, self.port),
            false => write!(formatter, "{}:{}", self.name, self.port),
        }
    }
}
