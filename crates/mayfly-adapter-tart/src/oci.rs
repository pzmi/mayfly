//! The raw manifest of an image, fetched by digest independently of Tart (ADR 0087).
//!
//! Tart never compares the manifest it is served with the digest it was asked for (2.41.1's
//! `VMStorageOCI.pull` names the entry by the served bytes' hash), so its cached copy proves
//! nothing about the digest, whether re-serialized (2.28.0) or as served (2.41.1); the image
//! store fetches the manifest's exact bytes itself and checks them against the digest before it
//! trusts any layout. [`ManifestSource`] is the
//! seam: [`RegistryManifests`] over HTTPS in production; the tests' source reads the fake
//! registry.
//!
//! [`RegistryManifests`] speaks the OCI distribution API directly: `GET /v2/<name>/manifests/
//! <digest>`, and on a `401` with a `Bearer` challenge the anonymous token flow. HTTPS only, no
//! redirect followed (but one, for the small blob `mayfly image init` reads:
//! [`RegistryManifests::small_blob`]), the whole fetch (token included) bounded by one deadline. The
//! body is read chunk by chunk and abandoned as soon as it passes [`MANIFEST_LIMIT`] (a stated
//! `Content-Length` above it is refused before any byte is read), so a hostile or broken registry
//! cannot make the daemon buffer more than the limit ([`read_capped`]).
//!
//! **The challenge is the registry's word, never trusted as a destination** ([`token_url`]): its
//! realm must be HTTPS on the registry's own host or a host the operator listed, never an IP
//! literal; its scope must be exactly `repository:<path>:pull`; and the token request resolves
//! its host only to public addresses ([`public`]): a name that resolves to a loopback,
//! link-local, private, shared or unique-local address is refused. The manifest request itself
//! goes to the configured registry, which may be private. Registry credentials are a broker
//! secret class (domain-model §9.3), wired when a private registry needs them; the anonymous
//! token is a [`Secret`], sent only as the bearer credential and never logged.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use mayfly_domain::{ImageDigest, Secret};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{ACCEPT, HeaderMap, LOCATION, WWW_AUTHENTICATE};
use reqwest::{StatusCode, Url};
use rustls::ClientConfig;
use rustls::pki_types::CertificateDer;
use rustls_platform_verifier::Verifier;

use crate::process::blocking::blocking;
use crate::verify::{Expected, MANIFEST_LIMIT, MANIFEST_V1, sha256_hex};

/// The most bytes of a token answer read.
const TOKEN_LIMIT: usize = 64 << 10;

/// The most bytes of a blob read whole: a VM's configuration has a few thousand.
pub const BLOB_LIMIT: usize = 1 << 20;

/// How long one fetch (with its token round trip) may take.
const FETCH_DEADLINE: Duration = Duration::from_secs(60);

/// Why a manifest was not fetched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchError {
    /// The registry does not hold it.
    NotFound,
    /// The answer was larger than the limit; reading stopped there.
    TooLarge,
    /// The registry could not be reached, refused, or answered something else.
    Failed,
}

/// Why a registry did not give what it was asked for, for a person to act on. Holds nothing the
/// registry wrote but a host's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryProblem {
    /// No connection, a certificate this computer does not trust, or an answer that broke off.
    Unreachable,
    /// It does not hold it.
    NotFound,
    /// The answer was larger than the limit.
    TooLarge,
    /// It gives it to nobody who does not log in. A registry may answer the same for a repository
    /// it does not have.
    LoginNeeded,
    /// It sends for a token to this host, which the operator did not list.
    TokenElsewhere(String),
    /// Its question for a token is not one this client answers.
    Challenge,
    /// It answered a request for a manifest or a token with another address: none is followed.
    SentOn,
    /// It keeps a blob where this client does not go ([`blob_redirect`]), or sent the request for it
    /// on twice.
    Redirected,
    /// The host that hands out its tokens or keeps a blob has this address here, which is not
    /// [`public`].
    NotPublic {
        /// The host's name.
        host: String,
        /// The first such address.
        address: IpAddr,
    },
    /// Any other status.
    Answered(u16),
    /// What it served does not hash to the digest it was asked for.
    OtherContent,
}

impl From<RegistryProblem> for FetchError {
    fn from(problem: RegistryProblem) -> Self {
        match problem {
            RegistryProblem::NotFound => Self::NotFound,
            RegistryProblem::TooLarge => Self::TooLarge,
            _ => Self::Failed,
        }
    }
}

impl From<FetchError> for RegistryProblem {
    fn from(error: FetchError) -> Self {
        match error {
            FetchError::NotFound => Self::NotFound,
            FetchError::TooLarge => Self::TooLarge,
            FetchError::Failed => Self::Unreachable,
        }
    }
}

/// Where the image store reads a raw manifest from.
pub trait ManifestSource: Send + Sync {
    /// The manifest of `<repository>@<digest>`, exactly as the registry serves it. The caller
    /// checks its hash: a source may return bytes that do not match.
    ///
    /// # Errors
    /// [`FetchError`].
    fn fetch(
        &self,
        repository: &str,
        digest: &ImageDigest,
    ) -> impl Future<Output = Result<Vec<u8>, FetchError>> + Send;
}

/// Whether `raw` is the manifest `digest` names and within the size limit. Pinned by
/// `tests::should_accept_a_manifest_only_when_its_exact_bytes_hash_to_the_digest`.
#[must_use]
pub fn matches(raw: &[u8], digest: &ImageDigest) -> bool {
    raw.len() <= MANIFEST_LIMIT
        && digest.as_str().strip_prefix("sha256:") == Some(sha256_hex(raw).as_str())
}

/// A body read chunk by chunk.
pub trait Chunks {
    /// The next chunk, `None` at the end.
    fn next_chunk(&mut self) -> impl Future<Output = Result<Option<Vec<u8>>, FetchError>>;
}

impl Chunks for reqwest::Response {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, FetchError> {
        self.chunk()
            .await
            .map(|chunk| chunk.map(|bytes| bytes.to_vec()))
            .map_err(|_| FetchError::Failed)
    }
}

/// Reads `body` until it ends, refusing [`FetchError::TooLarge`] as soon as more than `limit`
/// bytes arrived: nothing past the chunk that crossed it is requested. Pinned by
/// `tests::should_stop_reading_when_the_body_passes_the_limit`.
///
/// # Errors
/// [`FetchError::TooLarge`], or what the body failed with.
pub async fn read_capped<C: Chunks>(
    limit: usize,
    body_chunks: &mut C,
) -> Result<Vec<u8>, FetchError> {
    let mut body = Vec::new();
    while let Some(chunk) = body_chunks.next_chunk().await? {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(FetchError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A `Bearer` challenge's parameters (`realm`, `service`, `scope`); `None` for anything else.
/// Pinned by `tests::should_read_a_bearer_challenge_when_the_registry_asks_for_a_token`.
#[must_use]
pub fn bearer_challenge(header: &str) -> Option<(String, Vec<(String, String)>)> {
    let rest = header.strip_prefix("Bearer ")?;
    let mut realm = None;
    let mut params = Vec::new();
    for part in split_params(rest) {
        let (key, value) = part.split_once('=')?;
        let value = value.trim().trim_matches('"').to_owned();
        match key.trim() {
            "realm" => realm = Some(value),
            key @ ("service" | "scope") => params.push((key.to_owned(), value)),
            _ => {}
        }
    }
    Some((realm?, params))
}

/// Splits `a="x,y",b="z"` at the commas outside quotes.
fn split_params(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut start, mut quoted) = (0, false);
    for (i, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => {
                parts.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

/// Why a token challenge is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChallengeRefusal {
    /// Not a `Bearer` challenge with a realm, or a realm that does not parse.
    Unparseable,
    /// The realm is not HTTPS.
    NotHttps,
    /// The realm's host is an IP literal.
    IpLiteral,
    /// The realm's host is neither the registry's nor one the operator listed.
    ForeignHost(String),
    /// The scope is not `repository:<path>:pull`.
    Scope(String),
}

/// The token URL a registry's challenge asks for, only when it stays where it may: HTTPS, on
/// `registry`'s host or one of `realm_hosts`, not an IP literal, and scoped to pulling `path`.
/// Pinned by `tests::should_refuse_a_challenge_when_its_realm_or_scope_goes_elsewhere`.
///
/// # Errors
/// [`ChallengeRefusal`].
pub fn token_url(
    registry: &str,
    path: &str,
    header: &str,
    realm_hosts: &[String],
) -> Result<Url, ChallengeRefusal> {
    let (realm, params) = bearer_challenge(header).ok_or(ChallengeRefusal::Unparseable)?;
    let url = Url::parse_with_params(&realm, &params).map_err(|_| ChallengeRefusal::Unparseable)?;
    if url.scheme() != "https" {
        return Err(ChallengeRefusal::NotHttps);
    }
    let host = url
        .host_str()
        .ok_or(ChallengeRefusal::Unparseable)?
        .to_ascii_lowercase();
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.parse::<IpAddr>().is_ok() {
        return Err(ChallengeRefusal::IpLiteral);
    }
    let registry_host = Url::parse(&format!("https://{registry}/"))
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase));
    if registry_host.as_deref() != Some(host.as_str()) && !realm_hosts.contains(&host) {
        return Err(ChallengeRefusal::ForeignHost(host));
    }
    let wanted = format!("repository:{path}:pull");
    let scope = params
        .iter()
        .find(|(key, _)| key == "scope")
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    if scope != wanted {
        return Err(ChallengeRefusal::Scope(scope));
    }
    Ok(url)
}

/// Where a registry that answered a request for a blob at `asked` with a redirect to `location`
/// sent it, if this client goes there: HTTPS, a host by its name, and no user in the address. Only
/// for what is checked against its digest. Pinned by
/// `tests::should_follow_a_redirect_only_when_it_stays_on_https_and_names_a_host`.
#[must_use]
pub fn blob_redirect(asked: &Url, location: &str) -> Option<Url> {
    let to = asked.join(location).ok()?;
    let host = to.host_str()?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let allowed = to.scheme() == "https"
        && to.username().is_empty()
        && to.password().is_none()
        && bare.parse::<IpAddr>().is_err();
    allowed.then_some(to)
}

/// Whether `ip` is a public unicast address.
///
/// For IPv4 that is any but loopback, unspecified, private, shared (100.64/10), link-local, multicast,
/// documentation, IETF assignments (192.0.0/24), benchmarks (198.18/15) and reserved (240/4). For IPv6
/// it is global unicast (2000::/3) without IETF assignments and Teredo (2001::/23), 6to4 (2002::/16)
/// and documentation: whatever else can stand for an IPv4 address or a local one is refused. Two
/// ranges are judged by the IPv4 address in them: mapped ones, and the well-known NAT64 prefix
/// (`64:ff9b::/96`), by which a network with IPv6 alone reaches every IPv4 host. Its local variant
/// (`64:ff9b:1::/48`) does not say where the address is, so it is refused. Pinned by
/// `tests::should_call_an_address_public_when_it_is_public_unicast`.
#[must_use]
pub fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            let shared = a == 100 && (64..128).contains(&b);
            let special = (a, b, c) == (192, 0, 0) || (a == 198 && b & 0xfe == 18) || a >= 240;
            !(v4.is_loopback()
                || v4.is_unspecified()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_documentation()
                || shared
                || special
                || a == 0)
        }
        IpAddr::V6(v6) => {
            let [a, b, c, d, e, f, high, low] = v6.segments();
            if let Some(v4) = v6.to_ipv4_mapped() {
                public(IpAddr::V4(v4))
            } else if [a, b, c, d, e, f] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let bits = (u32::from(high) << 16) | u32::from(low);
                public(IpAddr::V4(Ipv4Addr::from_bits(bits)))
            } else {
                let special = (a == 0x2001 && (b < 0x200 || b == 0xdb8))
                    || a == 0x2002
                    || (a == 0x3fff && b < 0x1000);
                a & 0xe000 == 0x2000 && !special
            }
        }
    }
}

/// A name was not resolved, because an address it has is not [`public`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotPublic(pub IpAddr);

impl std::fmt::Display for NotPublic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("refused: not a public address")
    }
}

impl std::error::Error for NotPublic {}

/// A resolver that answers only when every address a name resolves to is [`public`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PublicOnly;

impl PublicOnly {
    /// The addresses of `host`, refused when any is not public.
    ///
    /// # Errors
    /// The name did not resolve, or resolved to an address that is not public.
    pub async fn addresses(host: String) -> Result<Vec<SocketAddr>, std::io::Error> {
        let resolved = blocking(move || {
            (host.as_str(), 443)
                .to_socket_addrs()
                .map(Iterator::collect::<Vec<_>>)
        })
        .await
        .map_err(|err| err.unwrap_or_else(|| std::io::Error::other("resolver lost")))?;
        if resolved.is_empty() {
            return Err(std::io::Error::other("no address"));
        }
        if let Some(addr) = resolved.iter().find(|addr| !public(addr.ip())) {
            return Err(std::io::Error::other(NotPublic(addr.ip())));
        }
        Ok(resolved)
    }
}

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addresses = Self::addresses(host).await?;
            let addrs: Addrs = Box::new(addresses.into_iter());
            Ok(addrs)
        })
    }
}

/// Manifests from the registry over HTTPS.
#[derive(Debug, Clone)]
pub struct RegistryManifests {
    client: reqwest::Client,
    token_client: reqwest::Client,
    realm_hosts: Vec<String>,
}

/// The TLS setup could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TlsSetupError;

fn tls(roots: Vec<CertificateDer<'static>>) -> Result<ClientConfig, TlsSetupError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier =
        Verifier::new_with_extra_roots(roots, Arc::clone(&provider)).map_err(|_| TlsSetupError)?;
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| TlsSetupError)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth())
}

/// No proxy is used, whatever the environment names: a proxy would look the host up itself, and
/// what [`PublicOnly`] checked would not be what is connected to. Tart's own pull is another matter: it
/// gets no proxy from mayfly, whose children's environment is cleared, but whether it takes the one
/// from macOS's settings is for HW-01 to see.
fn client(
    public_only: bool,
    roots: Vec<CertificateDer<'static>>,
) -> Result<reqwest::Client, TlsSetupError> {
    let builder = reqwest::Client::builder()
        .no_proxy()
        .tls_backend_preconfigured(tls(roots)?)
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(FETCH_DEADLINE);
    let builder = if public_only {
        builder.dns_resolver(Arc::new(PublicOnly))
    } else {
        builder
    };
    builder.build().map_err(|_| TlsSetupError)
}

impl RegistryManifests {
    /// A client trusting what the operating system trusts, HTTPS only, accepting a token realm
    /// on the registry's own host only.
    ///
    /// # Errors
    /// [`TlsSetupError`].
    pub fn new() -> Result<Self, TlsSetupError> {
        Self::with_realm_hosts(Vec::new())
    }

    /// As [`Self::new`], also accepting a token realm on each of `realm_hosts` (lowercase host
    /// names, from the operator's config: a registry whose tokens come from another host).
    ///
    /// # Errors
    /// [`TlsSetupError`].
    pub fn with_realm_hosts(realm_hosts: Vec<String>) -> Result<Self, TlsSetupError> {
        Ok(Self {
            client: client(false, Vec::new())?,
            token_client: client(true, Vec::new())?,
            realm_hosts,
        })
    }

    async fn body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, FetchError> {
        if response
            .content_length()
            .is_some_and(|len| len > u64::try_from(limit).unwrap_or(u64::MAX))
        {
            return Err(FetchError::TooLarge);
        }
        read_capped(limit, &mut response).await
    }

    async fn token(
        &self,
        registry: &str,
        path: &str,
        challenge: &HeaderMap,
    ) -> Result<Secret<String>, RegistryProblem> {
        let header = challenge
            .get(WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .ok_or(RegistryProblem::LoginNeeded)?;
        if bearer_challenge(header).is_none() {
            return Err(RegistryProblem::LoginNeeded);
        }
        let url = token_url(registry, path, header, &self.realm_hosts).map_err(|e| match e {
            ChallengeRefusal::ForeignHost(host) => RegistryProblem::TokenElsewhere(host),
            _ => RegistryProblem::Challenge,
        })?;
        let response = sent(self.token_client.get(url)).await?;
        if !response.status().is_success() {
            return Err(refused(response.status()));
        }
        let body = Self::body(response, TOKEN_LIMIT).await?;
        let answer: serde_json::Value =
            serde_json::from_slice(&body).map_err(|_| RegistryProblem::Challenge)?;
        answer["token"]
            .as_str()
            .or_else(|| answer["access_token"].as_str())
            .map(|token| Secret::new(token.to_owned()))
            .ok_or(RegistryProblem::Challenge)
    }

    /// What the registry of `repository` answers for `what` (`manifests/<reference>` or
    /// `blobs/<digest>`), asked again with a token when it wants one; and the address asked.
    async fn asked(
        &self,
        repository: &str,
        what: &str,
        accept: &'static str,
    ) -> Result<(reqwest::Response, Url), RegistryProblem> {
        let (registry, path) = repository
            .split_once('/')
            .ok_or(RegistryProblem::NotFound)?;
        let url = Url::parse(&format!("https://{registry}/v2/{path}/{what}"))
            .map_err(|_| RegistryProblem::NotFound)?;
        let request = || self.client.get(url.clone()).header(ACCEPT, accept);
        let mut response = sent(request()).await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            let token = self.token(registry, path, response.headers()).await?;
            response = sent(request().bearer_auth(token.expose())).await?;
        }
        Ok((response, url))
    }

    async fn manifest_within(
        &self,
        repository: &str,
        reference: &str,
    ) -> Result<Vec<u8>, RegistryProblem> {
        let what = format!("manifests/{reference}");
        let (response, _) = self.asked(repository, &what, MANIFEST_V1).await?;
        match response.status() {
            StatusCode::OK => Ok(Self::body(response, MANIFEST_LIMIT).await?),
            status => Err(refused(status)),
        }
    }

    /// The manifest at `reference`, a tag or a digest, exactly as served: for a command that
    /// resolves a tag once (`mayfly image init`). The data plane asks by digest alone
    /// ([`ManifestSource::fetch`]). The caller checks a digest.
    ///
    /// # Errors
    /// [`RegistryProblem`].
    pub async fn manifest(
        &self,
        repository: &str,
        reference: &str,
    ) -> Result<Vec<u8>, RegistryProblem> {
        tokio::time::timeout(FETCH_DEADLINE, self.manifest_within(repository, reference))
            .await
            .unwrap_or(Err(RegistryProblem::Unreachable))
    }

    /// The blob `expected` names, of at most [`BLOB_LIMIT`] bytes, checked against its size and
    /// digest. A registry may keep its blobs at another host: one redirect is followed
    /// ([`blob_redirect`]), to a public address only and without the token.
    ///
    /// # Errors
    /// [`RegistryProblem`].
    pub async fn small_blob(
        &self,
        repository: &str,
        expected: &Expected,
    ) -> Result<Vec<u8>, RegistryProblem> {
        tokio::time::timeout(FETCH_DEADLINE, self.blob_within(repository, expected))
            .await
            .unwrap_or(Err(RegistryProblem::Unreachable))
    }

    async fn blob_within(
        &self,
        repository: &str,
        expected: &Expected,
    ) -> Result<Vec<u8>, RegistryProblem> {
        let limit = usize::try_from(expected.size)
            .ok()
            .filter(|size| *size <= BLOB_LIMIT)
            .ok_or(RegistryProblem::TooLarge)?;
        let what = format!("blobs/sha256:{}", expected.sha256);
        let (mut response, asked) = self.asked(repository, &what, "*/*").await?;
        if response.status().is_redirection() {
            let to = response
                .headers()
                .get(LOCATION)
                .and_then(|to| blob_redirect(&asked, to.to_str().ok()?))
                .ok_or(RegistryProblem::Redirected)?;
            response = sent(self.token_client.get(to)).await?;
            if response.status().is_redirection() {
                return Err(RegistryProblem::Redirected);
            }
        }
        if response.status() != StatusCode::OK {
            return Err(refused(response.status()));
        }
        let blob = Self::body(response, limit).await?;
        if blob.len() == limit && sha256_hex(&blob) == expected.sha256 {
            Ok(blob)
        } else {
            Err(RegistryProblem::OtherContent)
        }
    }
}

/// The address for which [`PublicOnly`] refused the host of a request, if that is why it failed.
fn not_public(why: &reqwest::Error) -> Option<IpAddr> {
    let mut cause = std::error::Error::source(why);
    while let Some(now) = cause {
        let refused = now
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
            .and_then(|inner| inner.downcast_ref::<NotPublic>());
        if let Some(NotPublic(address)) = refused {
            return Some(*address);
        }
        cause = now.source();
    }
    None
}

async fn sent(request: reqwest::RequestBuilder) -> Result<reqwest::Response, RegistryProblem> {
    request
        .send()
        .await
        .map_err(|why| match (not_public(&why), why.url()) {
            (Some(address), Some(url)) => RegistryProblem::NotPublic {
                host: url.host_str().unwrap_or_default().to_owned(),
                address,
            },
            _ => RegistryProblem::Unreachable,
        })
}

/// What a status other than the wanted one says. Pinned by
/// `tests::should_say_what_a_status_means_when_a_registry_refuses`.
fn refused(status: StatusCode) -> RegistryProblem {
    match status {
        StatusCode::NOT_FOUND => RegistryProblem::NotFound,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => RegistryProblem::LoginNeeded,
        status if status.is_redirection() => RegistryProblem::SentOn,
        status => RegistryProblem::Answered(status.as_u16()),
    }
}

impl ManifestSource for RegistryManifests {
    async fn fetch(&self, repository: &str, digest: &ImageDigest) -> Result<Vec<u8>, FetchError> {
        Ok(self.manifest(repository, digest.as_str()).await?)
    }
}

#[cfg(test)]
mod tests {
    use mayfly_fake_registry::{FakeRegistry, GuestOs, Images, TartImage};

    use super::*;

    #[test]
    fn should_accept_a_manifest_only_when_its_exact_bytes_hash_to_the_digest() {
        // given
        let raw = br#"{"schemaVersion":2}"#;
        let digest = ImageDigest::new(&format!("sha256:{}", sha256_hex(raw))).expect("a digest");
        let reserialized = b"{\n  \"schemaVersion\": 2\n}";

        // when
        let judged = [matches(raw, &digest), matches(reserialized, &digest)];

        // then
        assert_eq!(judged, [true, false]);
    }

    /// Chunks from a list, counting how many were asked for; endless when the list is.
    struct Listed {
        chunks: Vec<Option<Vec<u8>>>,
        endless: bool,
        asked: usize,
    }

    impl Chunks for Listed {
        async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, FetchError> {
            self.asked += 1;
            if self.endless {
                return Ok(Some(vec![0u8; 1024]));
            }
            Ok(self.chunks.remove(0))
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime")
    }

    #[test]
    fn should_stop_reading_when_the_body_passes_the_limit() {
        // given: an endless body of 1 KiB chunks
        let mut body = Listed {
            chunks: Vec::new(),
            endless: true,
            asked: 0,
        };

        // when
        let read = runtime().block_on(read_capped(MANIFEST_LIMIT, &mut body));

        // then
        assert_eq!(read, Err(FetchError::TooLarge));
        assert_eq!(
            body.asked,
            MANIFEST_LIMIT / 1024 + 1,
            "no chunk past the one that crossed"
        );
    }

    #[test]
    fn should_return_the_body_when_it_ends_within_the_limit() {
        // given
        let mut body = Listed {
            chunks: vec![Some(b"ab".to_vec()), Some(b"cd".to_vec()), None],
            endless: false,
            asked: 0,
        };

        // when
        let read = runtime().block_on(read_capped(4, &mut body));

        // then
        assert_eq!(read, Ok(b"abcd".to_vec()));
    }

    #[test]
    fn should_refuse_a_challenge_when_its_realm_or_scope_goes_elsewhere() {
        // given
        let challenge = |realm: &str, scope: &str| {
            format!(r#"Bearer realm="{realm}",service="ghcr.io",scope="{scope}""#)
        };
        let pull = "repository:acme/runner:pull";
        let listed = vec!["auth.example".to_owned()];
        let cases = [
            (challenge("https://ghcr.io/token", pull), Ok(())),
            (challenge("https://auth.example/token", pull), Ok(())),
            (
                challenge("http://ghcr.io/token", pull),
                Err(ChallengeRefusal::NotHttps),
            ),
            (
                challenge("https://127.0.0.1/token", pull),
                Err(ChallengeRefusal::IpLiteral),
            ),
            (
                challenge("https://[::1]/token", pull),
                Err(ChallengeRefusal::IpLiteral),
            ),
            (
                challenge("https://metadata.internal/token", pull),
                Err(ChallengeRefusal::ForeignHost(
                    "metadata.internal".to_owned(),
                )),
            ),
            (
                challenge("https://ghcr.io/token", "repository:acme/runner:pull,push"),
                Err(ChallengeRefusal::Scope(
                    "repository:acme/runner:pull,push".to_owned(),
                )),
            ),
            (
                challenge("https://ghcr.io/token", "repository:other/image:pull"),
                Err(ChallengeRefusal::Scope(
                    "repository:other/image:pull".to_owned(),
                )),
            ),
            (
                r#"Basic realm="https://ghcr.io/""#.to_owned(),
                Err(ChallengeRefusal::Unparseable),
            ),
        ];

        for (header, expected) in cases {
            // when
            let judged = token_url("ghcr.io", "acme/runner", &header, &listed).map(drop);

            // then
            assert_eq!(judged, expected, "{header}");
        }
    }

    #[test]
    fn should_follow_a_redirect_only_when_it_stays_on_https_and_names_a_host() {
        // given
        let asked = Url::parse("https://ghcr.io/v2/a/b/blobs/sha256:00").expect("a url");
        let cases = [
            ("https://storage.example/x?sig=1", Some("storage.example")),
            ("/elsewhere", Some("ghcr.io")),
            ("http://storage.example/x", None),
            ("https://10.0.0.1/x", None),
            ("https://[fd00::1]/x", None),
            ("https://user@storage.example/x", None),
            ("file:///etc/passwd", None),
        ];

        for (location, expected) in cases {
            // when
            let to = blob_redirect(&asked, location);

            // then
            assert_eq!(to.as_ref().and_then(Url::host_str), expected, "{location}");
        }
    }

    const NAME: &str = "acme/mac";

    /// Runs `ask` with a client of `images`, whose registry is asked as `localhost`, and gives what
    /// it said and the paths of the requests, those with credentials marked by a `+`. A client that
    /// is not `strict` takes a loopback address for a public one.
    fn asked<T>(
        images: Images,
        strict: bool,
        ask: impl AsyncFnOnce(&RegistryManifests, &str) -> T,
    ) -> (T, Vec<String>) {
        let registry = FakeRegistry::start(images).expect("a registry");
        let roots = || vec![CertificateDer::from(registry.ca_der().to_vec())];
        let client = RegistryManifests {
            client: client(false, roots()).expect("a client"),
            token_client: client(strict, roots()).expect("a client"),
            realm_hosts: Vec::new(),
        };
        let repository = format!("localhost:{}/{NAME}", registry.addr().port());
        let said = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(ask(&client, &repository));
        let mut trusted = registry.authorized();
        let paths = registry.served().into_iter().map(|served| {
            let with = trusted.first() == Some(&served.path) && served.status != 401;
            if with {
                trusted.remove(0);
            }
            format!("{}{}", served.path, if with { "+" } else { "" })
        });
        (said, paths.collect())
    }

    /// An image, and its VM configuration's bytes and descriptor.
    fn image() -> (TartImage, Vec<u8>, Expected) {
        let image = TartImage::synthetic(b"oci", GuestOs::Macos);
        let config = crate::verify::layout(image.manifest())
            .expect("a layout")
            .config;
        let bytes = image.blobs()[&format!("sha256:{}", config.sha256)].clone();
        (image, bytes, config)
    }

    #[test]
    fn should_follow_one_redirect_without_the_token_when_a_blob_is_kept_elsewhere() {
        // given
        let (image, bytes, config) = image();
        let images = Images::new()
            .publish(NAME, &image)
            .ask_for_a_token()
            .redirect_blobs("/stored/{digest}?signature=secret");

        // when
        let (blob, paths) = asked(images, false, async |client, repository| {
            client.small_blob(repository, &config).await
        });

        // then
        assert_eq!(blob, Ok(bytes));
        let at = format!("/v2/{NAME}/blobs/sha256:{}", config.sha256);
        assert_eq!(
            paths,
            [
                at.clone(),
                "/token".to_owned(),
                format!("{at}+"),
                format!("/stored/sha256:{}", config.sha256),
            ]
        );
    }

    #[test]
    fn should_not_follow_when_a_blob_is_sent_on_twice_or_without_https() {
        // given
        let (image, _, config) = image();
        let cases = [
            ("/moved/{digest}", 2),
            ("http://storage.example/{digest}", 1),
        ];

        for (to, requests) in cases {
            // when
            let images = Images::new().publish(NAME, &image).redirect_blobs(to);
            let (blob, paths) = asked(images, false, async |client, repository| {
                client.small_blob(repository, &config).await
            });

            // then
            assert_eq!(blob, Err(RegistryProblem::Redirected), "{to}");
            assert_eq!(paths.len(), requests, "{to}: {paths:?}");
        }
    }

    #[test]
    fn should_name_the_address_when_the_token_or_the_blob_is_at_one_that_is_not_public() {
        // given: `localhost` is a loopback address, as any name may turn out to be
        let (image, _, config) = image();
        let images = || Images::new().publish(NAME, &image);
        let cases = [
            images().ask_for_a_token(),
            images().redirect_blobs("/stored/{digest}"),
        ];

        for images in cases {
            // when
            let (blob, paths) = asked(images, true, async |client, repository| {
                client.small_blob(repository, &config).await
            });

            // then: nothing was sent there
            let Err(RegistryProblem::NotPublic { host, address }) = blob else {
                panic!("{blob:?}");
            };
            assert_eq!(host, "localhost");
            assert!(address.is_loopback(), "{address}");
            assert_eq!(paths.len(), 1, "{paths:?}");
        }
    }

    #[test]
    fn should_say_that_nothing_answered_when_the_place_a_blob_is_kept_at_is_down() {
        // given: a port nothing listens on
        let (image, _, config) = image();
        let images = Images::new()
            .publish(NAME, &image)
            .redirect_blobs("https://localhost:9/{digest}");

        // when
        let (blob, _) = asked(images, false, async |client, repository| {
            client.small_blob(repository, &config).await
        });

        // then
        assert_eq!(blob, Err(RegistryProblem::Unreachable));
    }

    #[test]
    fn should_give_no_blob_when_it_is_another_or_larger_than_said() {
        // given
        let (image, bytes, config) = image();
        let sized = |size: usize| Expected {
            size: size as u64,
            sha256: config.sha256.clone(),
        };
        // a disk's part is served under a digest its bytes do not hash to
        let chunk = image
            .blobs()
            .iter()
            .find(|(digest, bytes)| format!("sha256:{}", sha256_hex(bytes)) != **digest)
            .expect("a part");
        let other = Expected {
            size: chunk.1.len() as u64,
            sha256: chunk.0.replace("sha256:", ""),
        };
        let cases = [
            (other, RegistryProblem::OtherContent),
            (sized(bytes.len() + 1), RegistryProblem::OtherContent),
            (sized(bytes.len() - 1), RegistryProblem::TooLarge),
            (sized(BLOB_LIMIT + 1), RegistryProblem::TooLarge),
        ];

        for (expected, problem) in cases {
            // when
            let images = Images::new().publish(NAME, &image);
            let (blob, _) = asked(images, false, async |client, repository| {
                client.small_blob(repository, &expected).await
            });

            // then
            assert_eq!(blob, Err(problem));
        }
    }

    #[test]
    fn should_give_the_served_bytes_when_a_manifest_is_asked_for_by_its_tag() {
        // given
        let (image, ..) = image();
        let images = || Images::new().serve_at(NAME, "latest", image.manifest());

        // when
        let (plain, _) = asked(images(), false, async |client, repository| {
            client.manifest(repository, "latest").await
        });
        let (with_token, paths) = asked(
            images().ask_for_a_token(),
            false,
            async |client, repository| client.manifest(repository, "latest").await,
        );
        let (none, _) = asked(images(), false, async |client, repository| {
            client.manifest(repository, "other").await
        });

        // then
        assert_eq!(plain.as_deref(), Ok(image.manifest()));
        assert_eq!(with_token.as_deref(), Ok(image.manifest()));
        assert_eq!(paths.len(), 3, "{paths:?}");
        assert_eq!(none, Err(RegistryProblem::NotFound));
    }

    #[test]
    fn should_say_what_a_status_means_when_a_registry_refuses() {
        // given
        let statuses = [404, 401, 403, 307, 503];

        // when
        let said = statuses.map(|s| refused(StatusCode::from_u16(s).expect("a status")));

        // then
        assert_eq!(
            said,
            [
                RegistryProblem::NotFound,
                RegistryProblem::LoginNeeded,
                RegistryProblem::LoginNeeded,
                RegistryProblem::SentOn,
                RegistryProblem::Answered(503),
            ]
        );
        assert_eq!(
            said.map(FetchError::from)[..2],
            [FetchError::NotFound, FetchError::Failed]
        );
    }

    #[test]
    fn should_call_an_address_public_when_it_is_public_unicast() {
        // given
        let addresses = [
            ("140.82.112.3", true),
            ("2606:4700::1111", true),
            ("127.0.0.1", false),
            ("10.1.2.3", false),
            ("172.16.0.1", false),
            ("192.168.1.1", false),
            ("169.254.169.254", false),
            ("100.64.0.1", false),
            ("0.0.0.0", false),
            ("::1", false),
            ("fe80::1", false),
            ("fd00::1", false),
            ("::ffff:10.0.0.1", false),
            ("::ffff:140.82.112.3", true),
            ("192.0.0.1", false),
            ("192.0.1.1", true),
            ("192.0.2.1", false),
            ("198.17.255.255", true),
            ("198.18.0.1", false),
            ("198.19.255.255", false),
            ("198.20.0.1", true),
            ("224.0.0.1", false),
            ("240.0.0.1", false),
            ("255.255.255.255", false),
            // NAT64: by the address in it
            ("64:ff9b::a9fe:a9fe", false),
            ("64:ff9b::7f00:1", false),
            ("64:ff9b::8c52:7003", true),
            ("64:ff9b:1::8c52:7003", false),
            ("2002:a9fe:a9fe::1", false),
            ("2001:0:4136:e378::1", false),
            ("2001:db8::1", false),
            ("2001:4860:4860::8888", true),
            ("3fff::1", false),
            ("::169.254.169.254", false),
            ("fec0::1", false),
            ("ff02::1", false),
            ("::", false),
        ];

        for (text, expected) in addresses {
            // when
            let judged = public(text.parse().expect("an address"));

            // then
            assert_eq!(judged, expected, "{text}");
        }
    }

    #[test]
    fn should_refuse_to_resolve_a_name_when_it_points_at_a_loopback_address() {
        // given
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime");

        // when
        let resolved = runtime.block_on(PublicOnly::addresses("localhost".to_owned()));

        // then
        assert!(resolved.is_err(), "{resolved:?}");
    }

    #[test]
    fn should_keep_the_token_out_of_debug_output_when_it_is_held() {
        // given
        let token = Secret::new("anonymous-token-value".to_owned());

        // when
        let shown = format!("{token:?}");

        // then
        assert!(!shown.contains("anonymous-token-value"));
    }

    #[test]
    fn should_read_a_bearer_challenge_when_the_registry_asks_for_a_token() {
        // given
        let header = r#"Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:a/b:pull,push""#;

        // when
        let parsed = bearer_challenge(header);
        let basic = bearer_challenge(r#"Basic realm="x""#);

        // then
        assert_eq!(
            parsed,
            Some((
                "https://ghcr.io/token".to_owned(),
                vec![
                    ("service".to_owned(), "ghcr.io".to_owned()),
                    ("scope".to_owned(), "repository:a/b:pull,push".to_owned()),
                ]
            ))
        );
        assert_eq!(basic, None);
    }
}
