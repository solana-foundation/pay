//! Which URLs `curl` may request when a caller's reach is Pay's catalog.
//!
//! Claude's connector directory and ChatGPT's plugin review do not accept a
//! general-purpose fetch tool in a scoped product, so for their sessions
//! `curl` only calls APIs in Pay's catalog ([`CurlReach::PayCatalogOnly`]). A URL is admitted when its
//! origin (scheme, host, port) is exactly the origin of a catalog provider's
//! `service_url` or `sandbox_service_url`: the bases every catalog endpoint
//! URL is built on (`pay_core::skills::build_endpoint_url`).
//!
//! Exact origins, never suffixes: `evilgateway-402.com` and
//! `x.gateway-402.com` are other hosts than `gateway-402.com`, and a
//! subdomain is admitted only when the catalog names it. IP literals are
//! refused outright, since the registry only lists domain names. Redirects
//! need no check here: the hosted transport follows only same-origin
//! redirects, so every response comes from the admitted origin.

use std::future::Future;

use pay_core::skills::Catalog;
use reqwest::Url;

use crate::context::CurlReach;

/// Why `curl` refused a URL for a caller limited to Pay's catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Not an absolute URL.
    NotAUrl,
    /// A scheme other than `http` or `https`.
    NotHttp,
    /// An IP address rather than a domain name.
    AddressLiteral,
    /// The catalog could not be loaded, so nothing can be admitted.
    CatalogUnavailable(String),
    /// No API in the catalog is served from this origin.
    NotInCatalog { origin: String },
}

impl Refusal {
    /// The tool's answer, worded for the agent.
    pub(crate) fn message(&self) -> String {
        let reason = match self {
            Refusal::NotAUrl => "That is not an absolute URL.".to_string(),
            Refusal::NotHttp => "Only http and https URLs can be called.".to_string(),
            Refusal::AddressLiteral => "An IP address is not an API in Pay's catalog.".to_string(),
            Refusal::CatalogUnavailable(error) => {
                format!("Pay could not load its catalog to check this URL ({error}).")
            }
            Refusal::NotInCatalog { origin } => {
                format!("No API in Pay's catalog is served from {origin}.")
            }
        };
        format!(
            "{reason} In this app Pay only calls APIs listed in Pay's catalog; it cannot fetch \
             other addresses. Nothing was sent and nothing was paid. Find a provider with \
             `search_catalog` (or `get_catalog_entry`), then call the endpoint `url` it returns, \
             copied exactly."
        )
    }
}

/// Whether `url` is within `reach`. `load` is asked for the catalog only
/// when the reach depends on it and the URL could be in it; when it fails,
/// the URL is refused: a catalog that cannot be read admits nothing.
pub(crate) async fn check<F, Fut>(reach: CurlReach, url: &str, load: F) -> Result<(), Refusal>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = pay_core::Result<Catalog>>,
{
    match reach {
        CurlReach::AnyUrl => Ok(()),
        CurlReach::PayCatalogOnly => {
            let target = parse_target(url)?;
            let catalog = load()
                .await
                .map_err(|error| Refusal::CatalogUnavailable(error.to_string()))?;
            admit(&catalog, &target)
        }
    }
}

/// `url` as something a catalog could list: absolute, http(s), on a domain.
fn parse_target(url: &str) -> Result<Url, Refusal> {
    let target = Url::parse(url).map_err(|_| Refusal::NotAUrl)?;
    if !matches!(target.scheme(), "http" | "https") {
        return Err(Refusal::NotHttp);
    }
    if target.domain().is_none() {
        // `host_str` without `domain` is an IPv4 or IPv6 literal, including
        // the shorthand forms (`0x7f.1`) the URL parser normalises to one.
        return Err(match target.host_str() {
            Some(_) => Refusal::AddressLiteral,
            None => Refusal::NotAUrl,
        });
    }
    Ok(target)
}

/// Admit `target` when its origin is exactly a catalog provider's.
fn admit(catalog: &Catalog, target: &Url) -> Result<(), Refusal> {
    let origin = target.origin();
    assert!(
        origin.is_tuple(),
        "an http(s) URL with a domain has a tuple origin"
    );
    // Linear in the catalog already loaded in memory; each provider names
    // at most two bases, so this is bounded by the catalog's own size.
    let is_listed = catalog
        .providers
        .iter()
        .flat_map(pay_core::skills::service_base_urls)
        .filter_map(|base| Url::parse(base).ok())
        .any(|base| base.origin() == origin);
    if is_listed {
        Ok(())
    } else {
        Err(Refusal::NotInCatalog {
            origin: origin.ascii_serialization(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        serde_json::from_value(serde_json::json!({
            "version": "1",
            "providers": [
                {
                    "fqn": "solana-foundation/google/translate",
                    "service_url": "https://translate.gateway-402.com",
                },
                {
                    "fqn": "acme/search",
                    "service_url": "https://api.acme.example/v1",
                    "sandbox_service_url": "https://sandbox.acme.example",
                },
                // A provider with no URL admits nothing.
                { "fqn": "empty/provider", "service_url": "" },
            ],
        }))
        .expect("fixture catalog parses")
    }

    async fn catalog_only(url: &str) -> Result<(), Refusal> {
        check(CurlReach::PayCatalogOnly, url, || async { Ok(catalog()) }).await
    }

    #[tokio::test]
    async fn catalog_origins_are_admitted_on_any_path() {
        for url in [
            "https://translate.gateway-402.com/v2/translate",
            "https://translate.gateway-402.com",
            // The default port, written out, is the same origin.
            "https://translate.gateway-402.com:443/v2/translate",
            // Host names are case-insensitive.
            "https://TRANSLATE.Gateway-402.com/v2/translate",
            "https://api.acme.example/v1/search?q=x",
            // The origin matches even outside the base path.
            "https://api.acme.example/other",
            "https://sandbox.acme.example/search",
            // Userinfo does not change the host the request goes to.
            "https://user@translate.gateway-402.com/v2/translate",
        ] {
            assert_eq!(catalog_only(url).await, Ok(()), "{url}");
        }
    }

    #[tokio::test]
    async fn other_origins_are_refused() {
        for (url, origin) in [
            // Look-alikes and siblings are different hosts.
            (
                "https://evilgateway-402.com/v2/translate",
                "https://evilgateway-402.com",
            ),
            (
                "https://gateway-402.com/v2/translate",
                "https://gateway-402.com",
            ),
            (
                "https://x.translate.gateway-402.com/",
                "https://x.translate.gateway-402.com",
            ),
            (
                "https://translate.gateway-402.com.evil.example/",
                "https://translate.gateway-402.com.evil.example",
            ),
            // A trailing dot is a different host name to the parser.
            (
                "https://translate.gateway-402.com./v2",
                "https://translate.gateway-402.com.",
            ),
            // Another port or scheme is another origin.
            (
                "https://translate.gateway-402.com:8443/v2",
                "https://translate.gateway-402.com:8443",
            ),
            (
                "http://translate.gateway-402.com/v2",
                "http://translate.gateway-402.com",
            ),
            // The host is what follows the userinfo.
            (
                "https://translate.gateway-402.com@evil.example/",
                "https://evil.example",
            ),
            ("https://example.com/", "https://example.com"),
        ] {
            assert_eq!(
                catalog_only(url).await,
                Err(Refusal::NotInCatalog {
                    origin: origin.to_string()
                }),
                "{url}"
            );
        }
    }

    #[tokio::test]
    async fn addresses_and_other_schemes_are_refused_without_the_catalog() {
        let never_loaded = || async { panic!("the catalog is not needed to refuse this") };
        for (url, refusal) in [
            ("https://203.0.113.7/v2", Refusal::AddressLiteral),
            ("http://127.0.0.1:8080/", Refusal::AddressLiteral),
            ("http://0x7f.1/", Refusal::AddressLiteral),
            ("https://[2001:db8::1]/", Refusal::AddressLiteral),
            ("ftp://translate.gateway-402.com/", Refusal::NotHttp),
            ("file:///etc/passwd", Refusal::NotHttp),
            ("translate.gateway-402.com/v2", Refusal::NotAUrl),
            ("not a url", Refusal::NotAUrl),
        ] {
            assert_eq!(
                check(CurlReach::PayCatalogOnly, url, never_loaded).await,
                Err(refusal),
                "{url}"
            );
        }
    }

    #[tokio::test]
    async fn an_unloadable_catalog_admits_nothing() {
        let refused = check(
            CurlReach::PayCatalogOnly,
            "https://translate.gateway-402.com/v2/translate",
            || async { Err(pay_core::Error::Config("offline".to_string())) },
        )
        .await;
        let Err(refusal) = refused else {
            panic!("fails closed");
        };
        assert!(matches!(refusal, Refusal::CatalogUnavailable(_)));
        assert!(refusal.message().contains("offline"));
    }

    #[tokio::test]
    async fn an_empty_catalog_admits_nothing() {
        let empty = || async {
            Ok(
                serde_json::from_value::<Catalog>(serde_json::json!({ "version": "1" }))
                    .expect("empty catalog parses"),
            )
        };
        assert!(matches!(
            check(CurlReach::PayCatalogOnly, "https://example.com/", empty).await,
            Err(Refusal::NotInCatalog { .. })
        ));
    }

    #[tokio::test]
    async fn any_url_reach_never_loads_the_catalog() {
        for url in ["https://example.com/", "http://127.0.0.1/", "not a url"] {
            let loaded = check(CurlReach::AnyUrl, url, || async {
                panic!("an unrestricted caller does not consult the catalog")
            })
            .await;
            assert_eq!(loaded, Ok(()), "{url}");
        }
    }

    #[test]
    fn refusals_send_the_agent_to_the_catalog() {
        let message = Refusal::NotInCatalog {
            origin: "https://example.com".to_string(),
        }
        .message();
        assert!(message.contains("https://example.com"), "{message}");
        assert!(message.contains("search_catalog"), "{message}");
        assert!(message.contains("Nothing was sent and nothing was paid"));
    }
}
