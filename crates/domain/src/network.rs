//! What a step may reach: the `network:` of a node, of a command and of the configuration.
//!
//! A list names hosts, and two of its words are not hosts. `open` is every public host. `localhost`
//! is this machine: the step starts servers here, as many test suites do, and connects to them.
//! Every host goes through the egress proxy. `localhost` cannot, because nothing stands between a
//! test and its own server, so it is a permission of the box itself. What an organization allows
//! says nothing of it, and only its list of denied hosts closes it.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::network_address::is_any_loopback_ip;
use crate::yaml::{YamlError, YamlNode, YamlValue};

/// The word that opens every public host.
const OPEN: &str = "open";

/// The word that opens the ports of this machine.
pub const LOCALHOST: &str = "localhost";

/// What a step or a command may reach. It is written, and kept in a run, as the list of its words.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(from = "Vec<String>", into = "Vec<String>")]
pub struct NetworkSpec {
    pub hosts: NetworkHosts,
    /// Servers that the step starts on this machine, and connections to them. Not the servers
    /// that other programs already have here.
    pub localhost: bool,
}

/// The hosts of other machines that a step or a command may reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkHosts {
    Listed(Vec<String>),
    /// Every public host.
    Open,
}

impl Default for NetworkHosts {
    fn default() -> Self {
        Self::Listed(Vec::new())
    }
}

impl NetworkSpec {
    /// Whether it opens nothing, as `none` says.
    #[must_use]
    pub fn is_none(&self) -> bool {
        *self == Self::default()
    }

    /// Whether it opens some host of another machine.
    #[must_use]
    pub fn reaches_hosts(&self) -> bool {
        self.hosts != NetworkHosts::default()
    }

    /// What the two open together.
    #[must_use]
    pub fn and(&self, other: &Self) -> Self {
        let hosts = match (&self.hosts, &other.hosts) {
            (NetworkHosts::Listed(ours), NetworkHosts::Listed(theirs)) => {
                let mut all = ours.clone();
                all.extend(theirs.iter().filter(|host| !ours.contains(host)).cloned());
                NetworkHosts::Listed(all)
            }
            _ => NetworkHosts::Open,
        };
        Self {
            hosts,
            localhost: self.localhost || other.localhost,
        }
    }

    /// Reads `none`, `open` or a list of words.
    pub(crate) fn parse(node: &YamlNode) -> Result<Self, YamlError> {
        match &node.value {
            YamlValue::Sequence(_) => Ok(parse_network_words(node)?.into()),
            YamlValue::String(word) if word == "none" => Ok(Self::default()),
            YamlValue::String(word) if word == OPEN => Ok(vec![word.clone()].into()),
            YamlValue::String(word) => Err(YamlError::at(
                "invalid-network",
                node.span,
                format!("unknown `network` value `{word}`; expected `none`, `open`, or a list"),
                Some(format!("write a list: `[{word}]`")),
            )),
            _ => Err(YamlError::at(
                "yaml-type",
                node.span,
                "network must be `none`, `open`, or a list of hosts",
                None,
            )),
        }
    }
}

/// Reads the words of a `network:` list. An address of this machine is refused: the proxy never
/// opens one, and the permission for this machine does not tell one port from another.
pub(crate) fn parse_network_words(list: &YamlNode) -> Result<Vec<String>, YamlError> {
    list.as_seq("network")?
        .iter()
        .map(|item| {
            let word = item.as_str("network host")?;
            if !is_localhost(word) && names_this_machine(word) {
                return Err(YamlError::at(
                    "invalid-network",
                    item.span,
                    format!("`{word}` is an address of this machine"),
                    Some(format!(
                        "write `{LOCALHOST}`: it opens every port to the servers that the step starts"
                    )),
                ));
            }
            Ok(word.to_string())
        })
        .collect()
}

/// Whether `word` of a list is the one that opens the ports of this machine.
#[must_use]
pub fn is_localhost(word: &str) -> bool {
    is_word(word, LOCALHOST)
}

fn is_word(written: &str, word: &str) -> bool {
    written.trim().eq_ignore_ascii_case(word)
}

/// Whether `word` is `localhost` or an address of it, with a port or a scheme or without them.
#[must_use]
pub fn names_this_machine(word: &str) -> bool {
    let word = word.trim();
    let address = word.split_once("://").map_or(word, |(_, rest)| rest);
    let address = address.split('/').next().unwrap_or(address);
    let host = match address.rsplit_once(':') {
        Some((host, _)) if !host.contains(':') || host.ends_with(']') => host,
        _ => address,
    };
    let host = host.trim_start_matches('[').trim_end_matches([']', '.']);
    let ip = host.parse::<IpAddr>();
    is_localhost(host) || ip.is_ok_and(|ip| is_any_loopback_ip(ip) || ip.is_unspecified())
}

impl From<Vec<String>> for NetworkSpec {
    fn from(words: Vec<String>) -> Self {
        let localhost = words.iter().any(|word| is_localhost(word));
        let hosts = if words.iter().any(|word| is_word(word, OPEN)) {
            NetworkHosts::Open
        } else {
            NetworkHosts::Listed(
                words
                    .into_iter()
                    .filter(|word| !is_localhost(word))
                    .collect(),
            )
        };
        Self { hosts, localhost }
    }
}

impl From<NetworkSpec> for Vec<String> {
    fn from(spec: NetworkSpec) -> Self {
        let mut words = match spec.hosts {
            NetworkHosts::Listed(hosts) => hosts,
            NetworkHosts::Open => vec![OPEN.to_string()],
        };
        if spec.localhost {
            words.push(LOCALHOST.to_string());
        }
        words
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::parse_yaml;

    fn parsed(text: &str) -> Result<NetworkSpec, YamlError> {
        NetworkSpec::parse(&parse_yaml(text).unwrap())
    }

    fn listed(hosts: &[&str], localhost: bool) -> NetworkSpec {
        NetworkSpec {
            hosts: NetworkHosts::Listed(hosts.iter().map(ToString::to_string).collect()),
            localhost,
        }
    }

    #[test]
    fn a_list_tells_its_words_from_its_hosts() {
        let open = NetworkSpec {
            hosts: NetworkHosts::Open,
            localhost: true,
        };
        for (text, meant) in [
            ("none", NetworkSpec::default()),
            ("[]", NetworkSpec::default()),
            ("[crates.io]", listed(&["crates.io"], false)),
            ("[localhost]", listed(&[], true)),
            ("[Localhost, crates.io]", listed(&["crates.io"], true)),
            ("[open, localhost, crates.io]", open),
        ] {
            let spec = parsed(text).unwrap();
            assert_eq!(spec, meant, "{text}");
            assert_eq!(spec.is_none(), matches!(text, "none" | "[]"), "{text}");
            assert_eq!(spec.reaches_hosts(), text.contains("crates.io"), "{text}");
            let kept = serde_json::to_string(&spec).unwrap();
            let read: NetworkSpec = serde_json::from_str(&kept).unwrap();
            assert_eq!(read, spec, "{text} as {kept}");
        }
        assert_eq!(parsed("open").unwrap(), parsed("[open]").unwrap());
    }

    #[test]
    fn an_address_of_this_machine_is_refused_with_the_word_that_opens_it() {
        for word in [
            "localhost:3000",
            "127.0.0.1",
            "127.0.0.1:5432",
            "\"[::1]:80\"",
            "\"::1\"",
            "0.0.0.0",
            "http://localhost:8080/health",
        ] {
            let refused = parsed(&format!("[{word}]")).unwrap_err();
            assert_eq!(refused.rule, "invalid-network", "{word}");
            assert!(refused.fix.unwrap().contains("`localhost`"), "{word}");
        }
        assert!(parsed("localhost")
            .unwrap_err()
            .fix
            .unwrap()
            .contains("[localhost]"));
        for host in ["localhost.example.com", "10.0.0.7", "api.example.com:8443"] {
            assert!(parsed(&format!("[{host}]")).is_ok(), "{host}");
        }
    }

    #[test]
    fn two_networks_open_together_what_each_one_opens() {
        let none = NetworkSpec::default();
        let servers = listed(&[], true);
        let hosts = listed(&["a.example", "b.example"], false);
        let more = listed(&["b.example", "c.example"], false);
        assert_eq!(none.and(&servers), servers);
        assert_eq!(hosts.and(&none), hosts);
        assert_eq!(
            hosts.and(&more).and(&servers),
            listed(&["a.example", "b.example", "c.example"], true)
        );
        let open: NetworkSpec = vec!["open".to_string()].into();
        assert_eq!(hosts.and(&open).hosts, NetworkHosts::Open);
    }
}
