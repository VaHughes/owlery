// SPDX-License-Identifier: GPL-3.0-or-later
//! What a host string means: an `ssh_config` alias, or an FTP address.
//!
//! Everything that stores a host — bookmarks, the workspace, the queue, the
//! journal, the per-host speed limits — stores one string, and `ssh` is the
//! thing that interprets it (invariant 12). An FTP server has nowhere in
//! `ssh_config` to live, so it is spelled as a URL in the same string:
//! `ftps://user@host:port` or `ftp://user@host:port`. This is the one place
//! that spelling is read, and the rule is deliberately narrow: **no `://` means
//! the string is handed to `ssh` verbatim**, so every alias already on disk
//! keeps meaning what it meant.
//!
//! The rendering is canonical — the default port is left off, a trailing slash
//! is dropped — because the string is also the key: the daemon caches one
//! connection per host string, `Secrets` files the password under it, and two
//! spellings of one server would be two sessions and two prompts.
//!
//! The password is never part of the string. It comes from `Secrets`, keyed on
//! the rendered address, which is how `owlery:vault` already works.

use std::fmt;

use crate::ftp::{FtpTarget, PlaintextWarning, DEFAULT_PORT};
use crate::Target;

/// An FTP or FTPS server, as the address names it. No password: see the
/// module doc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtpAddress {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// `ftps://` — explicit TLS before the login. `ftp://` is the clear.
    pub encrypted: bool,
}

/// Why a string with a scheme could not be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AddressError {
    #[error("{0}")]
    Invalid(String),
    /// A scheme this client does not speak — including `ssh://` and `sftp://`,
    /// which `ssh(1)` would take as a literal host name.
    #[error(
        "Owlery does not take {0}:// addresses — type an ssh_config alias or user@host for \
         SFTP, ftp:// / ftps://, s3://, or webdav:// / webdavs://"
    )]
    Scheme(String),
    #[error("a server address needs a host after the //")]
    NoHost,
    #[error("use a port number between 1 and 65535")]
    Port(String),
    #[error("leave the folder off the FTP address and open it after connecting")]
    Path(String),
}

/// Which arm a host string names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination<'a> {
    /// Anything without a scheme: an alias, `user@host`, an IP. `ssh` decides.
    Ssh(&'a Target),
    Ftp(FtpAddress),
    S3(crate::S3Address),
    WebDav(crate::WebDavAddress),
}

impl FtpAddress {
    /// Read an `ftp://` or `ftps://` address. `Ok(None)` when the string has
    /// no scheme at all — that is an SSH host and not this module's business.
    pub fn parse(s: &str) -> Result<Option<FtpAddress>, AddressError> {
        let s = s.trim();
        let Some((scheme, rest)) = s.split_once("://") else {
            return Ok(None);
        };
        let encrypted = match scheme.to_ascii_lowercase().as_str() {
            "ftps" => true,
            "ftp" => false,
            other => return Err(AddressError::Scheme(other.to_owned())),
        };
        if rest.contains(['?', '#', '\\']) || rest.chars().any(char::is_control) {
            return Err(AddressError::Invalid(
                "use an FTP address like ftps://user@host without a query or fragment".into(),
            ));
        }
        let (authority, path) = match rest.split_once('/') {
            Some((a, p)) => (a, p),
            None => (rest, ""),
        };
        if !path.is_empty() {
            return Err(AddressError::Path(path.to_owned()));
        }
        // The last `@` splits user from host, so a user name holding an `@`
        // still parses; a host never contains one.
        let (user, hostport) = match authority.rsplit_once('@') {
            Some((u, h)) => (u, h),
            None => ("anonymous", authority),
        };
        // User names become part of the tab title, saved workspace and queue.
        // Never interpret a pasted URL's password as part of the user name.
        if user.contains(':') {
            return Err(AddressError::Invalid(
                "leave the password out of the address. Owlery asks for it separately".into(),
            ));
        }
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') || h.ends_with(']') => (
                h,
                p.parse::<u16>()
                    .ok()
                    .filter(|p| *p != 0)
                    .ok_or_else(|| AddressError::Port(p.to_owned()))?,
            ),
            _ => (hostport, DEFAULT_PORT),
        };
        if host.is_empty() {
            return Err(AddressError::NoHost);
        }
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        if host.is_empty()
            || host.chars().any(char::is_whitespace)
            || host.contains(['[', ']'])
            || (host.contains(':') && host.parse::<std::net::Ipv6Addr>().is_err())
        {
            return Err(AddressError::Invalid(
                "check the FTP host name and port".into(),
            ));
        }
        Ok(Some(FtpAddress {
            host: host.to_owned(),
            port,
            user: if user.is_empty() { "anonymous" } else { user }.to_owned(),
            encrypted,
        }))
    }

    /// The canonical spelling: what is stored, cached and filed under.
    #[must_use]
    pub fn render(&self) -> String {
        self.to_string()
    }

    /// The transport's target for this address, once the password is known.
    ///
    /// A plaintext address builds its own [`PlaintextWarning`]: the human's
    /// acknowledgement happened at the window's gate before this server was
    /// ever connected to, and the typed gate the warning enforces — a warning
    /// built for one host cannot open another — still holds.
    #[must_use]
    pub fn target(&self, password: &str) -> FtpTarget {
        if self.encrypted {
            FtpTarget::ftps(&self.host, self.port, &self.user, password)
        } else {
            FtpTarget::plaintext(
                PlaintextWarning::for_host(&self.host),
                self.port,
                &self.user,
                password,
            )
        }
    }

    /// What the password prompt says. The tag it is filed under is the
    /// rendered address; this is the sentence beside the field.
    #[must_use]
    pub fn prompt(&self) -> String {
        format!("Password for {} at {}", self.user, self.host)
    }
}

impl fmt::Display for FtpAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}://{}@",
            if self.encrypted { "ftps" } else { "ftp" },
            self.user,
        )?;
        if self.host.contains(':') {
            write!(f, "[{}]", self.host)?;
        } else {
            f.write_str(&self.host)?;
        }
        if self.port != DEFAULT_PORT {
            write!(f, ":{}", self.port)?;
        }
        Ok(())
    }
}

impl Target {
    /// The stable key shared by sessions, jobs and credential storage. SSH
    /// aliases remain verbatim; URL endpoints have exactly one spelling.
    pub fn canonical_host(&self) -> Result<String, AddressError> {
        Ok(match self.destination()? {
            Destination::Ssh(target) => target.host.clone(),
            Destination::Ftp(address) => address.render(),
            Destination::S3(address) => address.render(),
            Destination::WebDav(address) => address.render(),
        })
    }

    /// Which arm this target is for. `Err` only for a scheme nobody speaks.
    pub fn destination(&self) -> Result<Destination<'_>, AddressError> {
        if let Some(a) = crate::S3Address::parse(&self.host)? {
            return Ok(Destination::S3(a));
        }
        if let Some(a) = crate::WebDavAddress::parse(&self.host)? {
            return Ok(Destination::WebDav(a));
        }
        Ok(match FtpAddress::parse(&self.host)? {
            Some(ftp) => Destination::Ftp(ftp),
            None => {
                crate::system_ssh::validate_host(&self.host)
                    .map_err(|why| AddressError::Invalid(why.into()))?;
                Destination::Ssh(self)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_cannot_become_a_bookmark_or_a_queue_key() {
        for host in [
            "ftp://name:example-pass@host",
            "ftps://name:example-pass@host/dir",
            "webdavs://name:example-pass@host",
            "s3://name:example-pass@host/bucket",
            "name:example-pass@host",
            "ftp://host?password=example-pass",
        ] {
            let target = Target {
                host: host.into(),
                config_file: None,
            };
            let error = target
                .canonical_host()
                .expect_err("must ask for credentials separately");
            assert!(!error.to_string().contains("example-pass"));
        }
    }

    #[test]
    fn ftp_rejects_ambiguous_addresses_before_asking_for_a_password() {
        for address in [
            "ftp://user\r\nother@host",
            "ftp://host:",
            "ftps://a:b:c",
            "ftp://a b",
            "ftp://host#fragment",
        ] {
            assert!(FtpAddress::parse(address).is_err(), "{address:?}");
        }
        let v6 = FtpAddress::parse("ftps://me@[::1]:2121").unwrap().unwrap();
        assert_eq!(v6.host, "::1");
        assert_eq!(v6.render(), "ftps://me@[::1]:2121");
    }

    #[test]
    fn anything_without_a_scheme_is_left_to_ssh() {
        for host in [
            "prod",
            "deploy@prod.example.com",
            "10.4.0.11",
            "user@10.0.0.1",
            "  spike  ",
        ] {
            assert_eq!(FtpAddress::parse(host).unwrap(), None, "{host}");
        }
        let t = Target {
            host: "prod".into(),
            config_file: None,
        };
        assert_eq!(t.destination().unwrap(), Destination::Ssh(&t));
    }

    #[test]
    fn an_ftps_address_parses_and_renders_canonically() {
        let a = FtpAddress::parse("ftps://owlery@127.0.0.1:2122/")
            .unwrap()
            .unwrap();
        assert_eq!(
            a,
            FtpAddress {
                host: "127.0.0.1".into(),
                port: 2122,
                user: "owlery".into(),
                encrypted: true,
            }
        );
        assert_eq!(a.render(), "ftps://owlery@127.0.0.1:2122");
        // The round trip is what keeps every stored host string meaning the
        // same server: render(parse(x)) == render(parse(render(parse(x)))).
        let again = FtpAddress::parse(&a.render()).unwrap().unwrap();
        assert_eq!(again, a);
    }

    #[test]
    fn the_default_port_and_user_are_left_off_the_rendering() {
        let a = FtpAddress::parse("FTP://files.example.com:21")
            .unwrap()
            .unwrap();
        assert!(!a.encrypted);
        assert_eq!(a.user, "anonymous");
        assert_eq!(a.port, 21);
        assert_eq!(a.render(), "ftp://anonymous@files.example.com");
        assert_eq!(
            FtpAddress::parse("ftp://files.example.com")
                .unwrap()
                .unwrap()
                .render(),
            "ftp://anonymous@files.example.com"
        );
    }

    #[test]
    fn a_user_name_may_hold_an_at_sign() {
        let a = FtpAddress::parse("ftps://me@corp.example@host.example.com")
            .unwrap()
            .unwrap();
        assert_eq!(a.user, "me@corp.example");
        assert_eq!(a.host, "host.example.com");
    }

    #[test]
    fn other_schemes_are_refused_with_a_sentence_and_nothing_else_is_guessed() {
        for bad in ["ssh://prod", "sftp://user@host", "http://x"] {
            let e = FtpAddress::parse(bad).unwrap_err();
            assert!(matches!(e, AddressError::Scheme(_)), "{bad}");
            assert!(e.to_string().contains("ftps://"), "{e}");
        }
        assert_eq!(
            FtpAddress::parse("ftp://").unwrap_err(),
            AddressError::NoHost
        );
        assert_eq!(
            FtpAddress::parse("ftp://@:21").unwrap_err(),
            AddressError::NoHost
        );
        assert!(matches!(
            FtpAddress::parse("ftp://h:abc").unwrap_err(),
            AddressError::Port(p) if p == "abc"
        ));
        assert!(matches!(
            FtpAddress::parse("ftp://h:0").unwrap_err(),
            AddressError::Port(_)
        ));
        assert!(matches!(
            FtpAddress::parse("ftp://h/srv/www").unwrap_err(),
            AddressError::Path(p) if p == "srv/www"
        ));
    }

    #[test]
    fn the_target_it_builds_carries_the_protection_the_scheme_asked_for() {
        let clear = FtpAddress::parse("ftp://u@h")
            .unwrap()
            .unwrap()
            .target("pw");
        assert!(clear.warning().is_some(), "plaintext carries its warning");
        assert_eq!(clear.warning().unwrap().host(), "h");
        let tls = FtpAddress::parse("ftps://u@h")
            .unwrap()
            .unwrap()
            .target("pw");
        assert!(tls.warning().is_none());
        assert_eq!(tls.user(), "u");
        assert_eq!(
            FtpAddress::parse("ftps://u@h").unwrap().unwrap().prompt(),
            "Password for u at h"
        );
    }
    #[test]
    fn every_connection_entry_point_can_share_one_credential_identity() {
        for (raw, canonical) in [
            (
                "s3://KEY@EXAMPLE.COM:443/bucket",
                "s3://KEY@example.com/bucket?region=us-east-1",
            ),
            (
                "WEBDAVS://user@EXAMPLE.COM:443/dav",
                "webdavs://user@example.com/dav/",
            ),
            ("ftps://user@example.com:21/", "ftps://user@example.com"),
            ("deploy@ssh-alias", "deploy@ssh-alias"),
        ] {
            let target = Target {
                host: raw.into(),
                config_file: None,
            };
            assert_eq!(target.canonical_host().unwrap(), canonical);
            let again = Target {
                host: canonical.into(),
                config_file: None,
            };
            assert_eq!(again.canonical_host().unwrap(), canonical);
        }
    }
}
