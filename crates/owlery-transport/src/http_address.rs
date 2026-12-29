// SPDX-License-Identifier: GPL-3.0-or-later
//! Secret-free, canonical endpoint identities for HTTP storage. Endpoint paths
//! are a connection's root, never an authority supplied by a server listing.
use crate::AddressError;
use percent_encoding::percent_decode_str;
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebDavAddress {
    pub endpoint: String,
    pub user: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Address {
    pub endpoint: String,
    pub access_key: String,
    pub bucket: String,
    pub region: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum S3Provider {
    Aws,
    R2,
    B2,
    Wasabi,
    Minio,
    DigitalOcean,
}

fn invalid(message: &str) -> AddressError {
    AddressError::Invalid(message.into())
}
pub(crate) fn decode(s: &str) -> Result<String, AddressError> {
    // percent_decode_str leaves malformed escapes intact; identities must not.
    let bytes = s.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'%'
            && (i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit())
        {
            return Err(invalid("malformed percent escape in address"));
        }
    }
    let s = percent_decode_str(s)
        .decode_utf8()
        .map_err(|_| invalid("address must be UTF-8"))?
        .into_owned();
    if s.chars().any(char::is_control) {
        return Err(invalid("control characters are not allowed in addresses"));
    }
    Ok(s)
}
/// A key from an S3 listing asked for with `encoding-type=url`.
///
/// That encoding is form encoding: a space arrives as `+`, and a plus that
/// was really in the key as `%2B`. [`decode`] is for URL paths, where `+` is
/// itself, so it read "my report.pdf" as "my+report.pdf".
pub(crate) fn decode_s3_key(s: &str) -> Result<String, AddressError> {
    decode(&s.replace('+', " "))
}
fn parse_url(s: &str, scheme: &str) -> Result<Url, AddressError> {
    if s.chars().any(char::is_control) || s.contains('\\') {
        return Err(invalid(
            "control characters and backslashes are not allowed in addresses",
        ));
    }
    // URL parsers normalize dot segments before the caller can inspect them.
    let raw = s
        .split_once("://")
        .ok_or_else(|| invalid("address needs a scheme"))?
        .1;
    for part in raw.split('/').skip(1) {
        let part = part.split(['?', '#']).next().unwrap_or("");
        let decoded = decode(part)?;
        if decoded == "." || decoded == ".." || decoded.contains('/') || decoded.contains('\\') {
            return Err(invalid(
                "address paths may not contain traversal or encoded separators",
            ));
        }
    }
    let mut url =
        Url::parse(&format!("{scheme}://{raw}")).map_err(|_| invalid("invalid server address"))?;
    if url.host_str().is_none() {
        return Err(AddressError::NoHost);
    }
    if url.password().is_some() {
        return Err(invalid(
            "leave passwords and secret keys out of the address; Owlery asks separately",
        ));
    }
    if url.fragment().is_some() {
        return Err(invalid("address fragments are not supported"));
    }
    if url.port() == Some(0) {
        return Err(invalid("port must be between 1 and 65535"));
    }
    if s.to_ascii_lowercase().starts_with("s3+http://")
        && scheme == "http"
        && !matches!(url.host(), Some(url::Host::Ipv4(a)) if a.is_loopback())
        && !matches!(url.host(), Some(url::Host::Ipv6(a)) if a.is_loopback())
    {
        return Err(invalid("unencrypted HTTP storage is allowed only on a loopback IP; use TLS for network servers"));
    }
    url.set_fragment(None);
    Ok(url)
}
impl WebDavAddress {
    pub fn parse(s: &str) -> Result<Option<Self>, AddressError> {
        let s = s.trim();
        let Some((scheme, _)) = s.split_once("://") else {
            return Ok(None);
        };
        let tls = match scheme.to_ascii_lowercase().as_str() {
            "webdavs" => true,
            "webdav" => false,
            _ => return Ok(None),
        };
        let mut url = parse_url(s, if tls { "https" } else { "http" })?;
        if url.query().is_some() {
            return Err(invalid("WebDAV addresses do not take query parameters"));
        }
        let user = decode(url.username())?;
        url.set_username("")
            .map_err(|_| invalid("invalid user name"))?;
        let root = url.path().trim_end_matches('/').to_owned() + "/";
        url.set_path(&root);
        Ok(Some(Self {
            endpoint: url.to_string(),
            user,
        }))
    }
    pub fn render(&self) -> String {
        let Ok(mut url) = Url::parse(&self.endpoint) else {
            return "invalid-storage-endpoint".into();
        };
        if url
            .set_username(
                &percent_encoding::utf8_percent_encode(
                    &self.user,
                    percent_encoding::NON_ALPHANUMERIC,
                )
                .to_string(),
            )
            .is_err()
        {
            return "invalid-storage-endpoint".into();
        }
        let s = url.to_string();
        format!(
            "{}{}",
            if url.scheme() == "https" {
                "webdavs"
            } else {
                "webdav"
            },
            &s[s.find(':').unwrap()..]
        )
    }
    pub fn prompt(&self) -> String {
        format!("WebDAV password for {} at {}", self.user, self.endpoint)
    }
}
impl S3Address {
    pub fn parse(s: &str) -> Result<Option<Self>, AddressError> {
        let s = s.trim();
        let Some((scheme, _)) = s.split_once("://") else {
            return Ok(None);
        };
        let tls = match scheme.to_ascii_lowercase().as_str() {
            "s3" => true,
            "s3+http" => false,
            _ => return Ok(None),
        };
        let mut url = parse_url(s, if tls { "https" } else { "http" })?;
        let access_key = decode(url.username())?;
        if access_key.is_empty()
            || !access_key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(invalid(
                "S3 addresses need an access key ID before @ (the secret is asked separately)",
            ));
        }
        let bucket = decode(url.path().trim_matches('/'))?;
        if bucket.is_empty()
            || bucket.contains('/')
            || !bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        {
            return Err(invalid(
                "an S3 address needs one lowercase bucket name after the host",
            ));
        }
        let mut region = None;
        for (key, value) in url.query_pairs() {
            if key != "region" || region.is_some() {
                return Err(invalid(
                    "the only S3 address query parameter is region, exactly once",
                ));
            }
            if value.is_empty()
                || !value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(invalid("invalid S3 region"));
            }
            region = Some(value.into_owned());
        }
        let region = region.unwrap_or_else(|| "us-east-1".into());
        url.set_username("")
            .map_err(|_| invalid("invalid access key"))?;
        url.set_query(None);
        url.set_path("/");
        Ok(Some(Self {
            endpoint: url.to_string(),
            access_key,
            bucket,
            region,
        }))
    }
    pub fn render(&self) -> String {
        let Ok(mut url) = Url::parse(&self.endpoint) else {
            return "invalid-storage-endpoint".into();
        };
        if url.set_username(&self.access_key).is_err() {
            return "invalid-storage-endpoint".into();
        }
        url.set_path(&self.bucket);
        url.query_pairs_mut().append_pair("region", &self.region);
        let s = url.to_string();
        format!(
            "{}{}",
            if url.scheme() == "https" {
                "s3"
            } else {
                "s3+http"
            },
            &s[s.find(':').unwrap()..]
        )
    }
    pub fn prompt(&self) -> String {
        format!(
            "S3 secret access key for {} at {}",
            self.access_key, self.endpoint
        )
    }
    /// Provider presets produce ordinary editable addresses. `location` is an
    /// AWS/B2/Wasabi/Spaces region, R2 account ID, or full MinIO endpoint URL.
    pub fn preset(
        provider: S3Provider,
        access_key: &str,
        bucket: &str,
        location: &str,
    ) -> Result<Self, AddressError> {
        if provider != S3Provider::Minio
            && (location.is_empty()
                || !location
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        {
            return Err(invalid("invalid provider region or account ID"));
        }
        let (endpoint, region) = match provider {
            S3Provider::Aws => (format!("https://s3.{location}.amazonaws.com"), location),
            S3Provider::R2 => (
                format!("https://{location}.r2.cloudflarestorage.com"),
                "auto",
            ),
            S3Provider::B2 => (format!("https://s3.{location}.backblazeb2.com"), location),
            S3Provider::Wasabi => (format!("https://s3.{location}.wasabisys.com"), location),
            S3Provider::DigitalOcean => (
                format!("https://{location}.digitaloceanspaces.com"),
                location,
            ),
            S3Provider::Minio => (location.to_owned(), "us-east-1"),
        };
        let url = Url::parse(&endpoint).map_err(|_| invalid("invalid provider endpoint"))?;
        if !matches!(url.scheme(), "https" | "http")
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(invalid(
                "provider endpoint must be an HTTP(S) origin without credentials, path, or query",
            ));
        }
        let schema = if url.scheme() == "https" {
            "s3"
        } else {
            "s3+http"
        };
        let authority = &endpoint[endpoint.find("://").unwrap() + 3..].trim_end_matches('/');
        Self::parse(&format!(
            "{schema}://{access_key}@{authority}/{bucket}?region={region}"
        ))?
        .ok_or_else(|| invalid("invalid S3 preset"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn secrets_traversal_and_queries_never_enter_identity() {
        for url in [
            "webdavs://user:secret@host/",
            "webdavs://host/x/../y",
            "webdavs://host/%2e%2e/x",
            "webdavs://host/x%2fy",
            "webdavs://host/?token=secret",
            "webdavs://host/#secret",
        ] {
            assert!(WebDavAddress::parse(url).is_err(), "{url}");
        }
        for url in [
            "s3://KEY:secret@host/bucket",
            "s3://KEY@host/bucket?token=secret",
            "s3://KEY@host/bucket?region=a&region=b",
            "s3://KEY@host/bucket/child",
            "s3://KEY@host/bucket?region=a%0Ab",
        ] {
            assert!(S3Address::parse(url).is_err(), "{url}");
        }
    }
    #[test]
    fn canonical_identities_roundtrip() {
        let dav = WebDavAddress::parse("WEBDAVS://me@EXAMPLE.COM:443/dav/%E2%98%83")
            .unwrap()
            .unwrap();
        assert_eq!(dav.render(), "webdavs://me@example.com/dav/%E2%98%83/");
        assert_eq!(WebDavAddress::parse(&dav.render()).unwrap().unwrap(), dav);
        let s3 = S3Address::parse("s3://KEY@EXAMPLE.COM:443/my-bucket/")
            .unwrap()
            .unwrap();
        assert_eq!(
            s3.render(),
            "s3://KEY@example.com/my-bucket?region=us-east-1"
        );
        assert_eq!(S3Address::parse(&s3.render()).unwrap().unwrap(), s3);
    }
    #[test]
    fn presets_are_regular_addresses() {
        for provider in [
            S3Provider::Aws,
            S3Provider::B2,
            S3Provider::Wasabi,
            S3Provider::DigitalOcean,
            S3Provider::R2,
        ] {
            let a = S3Address::preset(provider, "KEY", "bucket", "us-east-1").unwrap();
            assert_eq!(S3Address::parse(&a.render()).unwrap().unwrap(), a);
        }
        assert!(
            S3Address::preset(S3Provider::Minio, "KEY", "bucket", "http://127.0.0.1:9000").is_ok()
        );
        assert!(
            S3Address::preset(S3Provider::Minio, "KEY", "bucket", "http://remote:9000").is_err()
        );
    }
}
