//! Paid APIs listed as tools of their own, for a caller whose connector
//! directory wants every operation the model can run exposed upfront
//! (ChatGPT's review: "expose each model-callable operation upfront as a
//! separate tool"). Such a caller is listed these instead of `curl` and the
//! catalog tools ([`ToolSurface::NamedApis`]).
//!
//! Each tool is one endpoint of one catalog provider, with a typed input
//! schema, built into the request `curl` would send. It is paid the same
//! way: the call runs through `curl`'s own code, with the caller's
//! [`CurlReach`], so a catalog-only caller's URL is still checked against
//! the catalog before anything is sent or paid.
//!
//! [`ToolSurface::NamedApis`]: crate::context::ToolSurface::NamedApis
//! [`CurlReach`]: crate::context::CurlReach

use rmcp::handler::server::common::schema_for_type;
use rmcp::model::JsonObject;
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

use crate::tools::curl::{BodyParam, Params as CurlParams};

/// Results a search returns at most. Exa allows more; ten keeps an answer
/// readable in a chat and the response small.
const SEARCH_RESULTS_MAX: u32 = 10;
const SEARCH_RESULTS_DEFAULT: u32 = 5;
/// Pages one `read_webpage` call fetches at most, and characters kept per
/// page: enough for an article, bounded so a reply stays a few tens of KB.
const WEBPAGES_MAX: usize = 5;
const WEBPAGE_CHARACTERS_MAX: u32 = 20_000;
/// Characters one translation sends. Google's synchronous limit is 30,000
/// code points per request; 10,000 keeps a reply small.
const TRANSLATION_CHARACTERS_MAX: usize = 10_000;
/// Places a search returns at most; Google's own ceiling is 20.
const PLACES_MAX: u32 = 20;
const PLACES_DEFAULT: u32 = 5;
/// Address lines one validation takes; postal addresses fit in four.
const ADDRESS_LINES_MAX: usize = 4;
/// Any input string past this is a mistake, not a query.
const TEXT_CHARACTERS_MAX: usize = 2_000;

/// The Google gateways replace the project segment of a path with their
/// own project (`path_rewrites` in gateway-402), so any name works here.
const GOOGLE_PROJECT_PLACEHOLDER: &str = "pay";

/// The fields a place search returns. Google refuses a search without a
/// field mask; it may be passed as the `fields` query parameter.
const PLACE_FIELDS: &str = "places.displayName,places.formattedAddress,places.rating,\
places.userRatingCount,places.googleMapsUri,places.websiteUri,places.nationalPhoneNumber";

/// Every tool a [`ToolSurface::NamedApis`] caller is listed in place of
/// `curl` and the catalog tools.
///
/// [`ToolSurface::NamedApis`]: crate::context::ToolSurface::NamedApis
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedApi {
    WebSearch,
    ReadWebpage,
    TranslateText,
    FindPlaces,
    ReadImageText,
    ValidateAddress,
}

impl NamedApi {
    pub const ALL: [NamedApi; 6] = [
        NamedApi::WebSearch,
        NamedApi::ReadWebpage,
        NamedApi::TranslateText,
        NamedApi::FindPlaces,
        NamedApi::ReadImageText,
        NamedApi::ValidateAddress,
    ];

    pub fn from_name(name: &str) -> Option<NamedApi> {
        NamedApi::ALL.into_iter().find(|api| api.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            NamedApi::WebSearch => "web_search",
            NamedApi::ReadWebpage => "read_webpage",
            NamedApi::TranslateText => "translate_text",
            NamedApi::FindPlaces => "find_places",
            NamedApi::ReadImageText => "read_image_text",
            NamedApi::ValidateAddress => "validate_address",
        }
    }

    fn title(self) -> &'static str {
        match self {
            NamedApi::WebSearch => "Search the web",
            NamedApi::ReadWebpage => "Read web pages",
            NamedApi::TranslateText => "Translate text",
            NamedApi::FindPlaces => "Find places",
            NamedApi::ReadImageText => "Read the text in an image",
            NamedApi::ValidateAddress => "Validate a postal address",
        }
    }

    fn description(self) -> &'static str {
        match self {
            NamedApi::WebSearch => {
                "Search the web with Exa and return ranked results with their titles, URLs and \
                 publication dates. A paid call: the wallet's owner approves it \
                 before it is made."
            }
            NamedApi::ReadWebpage => {
                "Fetch the readable text of up to five public web pages with Exa. A paid call: \
                 the wallet's owner approves it before it is made."
            }
            NamedApi::TranslateText => {
                "Translate text into another language with Google Cloud Translation. A paid call \
                : the wallet's owner approves it before it is made."
            }
            NamedApi::FindPlaces => {
                "Find businesses and places matching a text search with Google Places, with \
                 their addresses, ratings, phone numbers and map links. A paid call: the wallet's owner approves it before it is made."
            }
            NamedApi::ReadImageText => {
                "Read the text in an image at a public URL with Google Cloud Vision (OCR). A \
                 paid call: the wallet's owner approves it before it is made."
            }
            NamedApi::ValidateAddress => {
                "Check and complete a postal address with Google Address Validation, returning \
                 the standardized address and how well it was verified. A paid call: the wallet's owner approves it before it is made."
            }
        }
    }

    /// The same generator the router uses for its tools' schemas.
    fn input_schema(self) -> Arc<JsonObject> {
        match self {
            NamedApi::WebSearch => schema_for_type::<WebSearch>(),
            NamedApi::ReadWebpage => schema_for_type::<ReadWebpage>(),
            NamedApi::TranslateText => schema_for_type::<TranslateText>(),
            NamedApi::FindPlaces => schema_for_type::<FindPlaces>(),
            NamedApi::ReadImageText => schema_for_type::<ReadImageText>(),
            NamedApi::ValidateAddress => schema_for_type::<ValidateAddress>(),
        }
    }

    /// The tool as listed. Every one spends money, which cannot be undone
    /// (destructive, not idempotent), and calls a third party's service
    /// (open world), the same hints as `curl`.
    pub fn tool(self) -> rmcp::model::Tool {
        let hints = rmcp::model::ToolAnnotations::with_title(self.title())
            .read_only(false)
            .destructive(true)
            .idempotent(false)
            .open_world(true);
        rmcp::model::Tool::new(self.name(), self.description(), self.input_schema())
            .with_title(self.title())
            .with_annotations(hints)
    }

    /// The `curl` request this tool's `arguments` stand for, or why they
    /// cannot be sent.
    pub fn request(self, arguments: Value) -> Result<CurlParams, rmcp::ErrorData> {
        let (url, body) = match self {
            NamedApi::WebSearch => web_search(parse(self, arguments)?)?,
            NamedApi::ReadWebpage => read_webpage(parse(self, arguments)?)?,
            NamedApi::TranslateText => translate_text(parse(self, arguments)?)?,
            NamedApi::FindPlaces => find_places(parse(self, arguments)?)?,
            NamedApi::ReadImageText => read_image_text(parse(self, arguments)?)?,
            NamedApi::ValidateAddress => validate_address(parse(self, arguments)?)?,
        };
        assert!(
            url.starts_with("https://"),
            "{}: a catalog URL",
            self.name()
        );
        assert!(body.is_object(), "{}: a JSON body", self.name());
        Ok(CurlParams {
            url,
            method: Some("POST".to_string()),
            headers: None,
            body: Some(BodyParam::Json(body)),
            body_file: None,
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WebSearch {
    /// What to search for, in plain words.
    query: String,
    /// How many results to return, 1 to 10. Defaults to 5.
    max_results: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadWebpage {
    /// Public http(s) URLs of the pages to read, 1 to 5.
    urls: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TranslateText {
    /// The text to translate, up to 10,000 characters.
    text: String,
    /// The language to translate into, as a BCP-47 code such as "es" or "ja".
    target_language: String,
    /// The text's language, as a BCP-47 code. Detected when left out.
    source_language: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindPlaces {
    /// What and where, for example "vegan restaurants in Lisbon".
    query: String,
    /// How many places to return, 1 to 20. Defaults to 5.
    max_results: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadImageText {
    /// Public http(s) URL of the image.
    image_url: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ValidateAddress {
    /// The address, one line per element, for example
    /// ["1600 Amphitheatre Pkwy", "Mountain View, CA 94043"]. Up to 4 lines.
    address_lines: Vec<String>,
    /// The country, as a CLDR region code such as "US" or "FR". Inferred
    /// when left out.
    region_code: Option<String>,
}

fn parse<T: serde::de::DeserializeOwned>(
    api: NamedApi,
    arguments: Value,
) -> Result<T, rmcp::ErrorData> {
    serde_json::from_value(arguments)
        .map_err(|error| rmcp::ErrorData::invalid_params(format!("{}: {error}", api.name()), None))
}

type Request = Result<(String, Value), rmcp::ErrorData>;

fn web_search(input: WebSearch) -> Request {
    let query = text("query", &input.query, TEXT_CHARACTERS_MAX)?;
    let results = count(
        "max_results",
        input.max_results,
        SEARCH_RESULTS_DEFAULT,
        SEARCH_RESULTS_MAX,
    )?;
    Ok((
        "https://api.exa.ai/search".to_string(),
        json!({ "query": query, "numResults": results, "type": "auto" }),
    ))
}

fn read_webpage(input: ReadWebpage) -> Request {
    if input.urls.is_empty() || input.urls.len() > WEBPAGES_MAX {
        return Err(invalid(format!(
            "urls: pass 1 to {WEBPAGES_MAX} URLs, not {}",
            input.urls.len()
        )));
    }
    let urls = input
        .urls
        .iter()
        .map(|url| public_url("urls", url))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((
        "https://api.exa.ai/contents".to_string(),
        json!({ "urls": urls, "text": { "maxCharacters": WEBPAGE_CHARACTERS_MAX } }),
    ))
}

fn translate_text(input: TranslateText) -> Request {
    let content = text("text", &input.text, TRANSLATION_CHARACTERS_MAX)?;
    let mut body = json!({
        "contents": [content],
        "targetLanguageCode": language("target_language", &input.target_language)?,
        "mimeType": "text/plain",
    });
    if let Some(source) = &input.source_language {
        body["sourceLanguageCode"] = json!(language("source_language", source)?);
    }
    Ok((
        format!(
            "https://translate.google.gateway-402.com/v3/projects/{GOOGLE_PROJECT_PLACEHOLDER}/locations/global:translateText"
        ),
        body,
    ))
}

fn find_places(input: FindPlaces) -> Request {
    let query = text("query", &input.query, TEXT_CHARACTERS_MAX)?;
    let results = count("max_results", input.max_results, PLACES_DEFAULT, PLACES_MAX)?;
    Ok((
        format!("https://places.google.gateway-402.com/v1/places:searchText?fields={PLACE_FIELDS}"),
        json!({ "textQuery": query, "maxResultCount": results }),
    ))
}

fn read_image_text(input: ReadImageText) -> Request {
    let image = public_url("image_url", &input.image_url)?;
    Ok((
        "https://vision.google.gateway-402.com/v1/images:annotate".to_string(),
        json!({ "requests": [{
            "image": { "source": { "imageUri": image } },
            "features": [{ "type": "TEXT_DETECTION" }],
        }] }),
    ))
}

fn validate_address(input: ValidateAddress) -> Request {
    if input.address_lines.is_empty() || input.address_lines.len() > ADDRESS_LINES_MAX {
        return Err(invalid(format!(
            "address_lines: pass 1 to {ADDRESS_LINES_MAX} lines, not {}",
            input.address_lines.len()
        )));
    }
    let lines = input
        .address_lines
        .iter()
        .map(|line| text("address_lines", line, TEXT_CHARACTERS_MAX))
        .collect::<Result<Vec<_>, _>>()?;
    let mut address = json!({ "addressLines": lines });
    if let Some(region) = &input.region_code {
        address["regionCode"] = json!(language("region_code", region)?);
    }
    Ok((
        "https://addressvalidation.google.gateway-402.com/v1:validateAddress".to_string(),
        json!({ "address": address }),
    ))
}

fn invalid(message: String) -> rmcp::ErrorData {
    rmcp::ErrorData::invalid_params(message, None)
}

/// `value` trimmed, refused when empty or longer than `max` characters.
fn text<'a>(field: &str, value: &'a str, max: usize) -> Result<&'a str, rmcp::ErrorData> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(invalid(format!("{field}: must not be empty")));
    }
    let characters = trimmed.chars().count();
    if characters > max {
        return Err(invalid(format!(
            "{field}: {characters} characters, more than {max}"
        )));
    }
    Ok(trimmed)
}

/// A count the caller may leave out, within `1..=max`.
fn count(field: &str, value: Option<u32>, default: u32, max: u32) -> Result<u32, rmcp::ErrorData> {
    assert!(
        (1..=max).contains(&default),
        "{field}: default within bounds"
    );
    match value {
        None => Ok(default),
        Some(n) if (1..=max).contains(&n) => Ok(n),
        Some(n) => Err(invalid(format!("{field}: {n} is not between 1 and {max}"))),
    }
}

/// A language or region code: letters, digits and hyphens, as BCP-47 and
/// CLDR codes are. Anything else is not a code.
fn language<'a>(field: &str, value: &'a str) -> Result<&'a str, rmcp::ErrorData> {
    /// The longest BCP-47 tags in use (`zh-Hant-TW`, `sr-Latn-RS`) fit.
    const CODE_CHARACTERS_MAX: usize = 16;
    let code = value.trim();
    let is_code = !code.is_empty()
        && code.len() <= CODE_CHARACTERS_MAX
        && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if is_code {
        Ok(code)
    } else {
        Err(invalid(format!(
            "{field}: \"{value}\" is not a language or region code"
        )))
    }
}

/// A public http(s) URL to hand to a provider, which fetches it itself.
fn public_url<'a>(field: &str, value: &'a str) -> Result<&'a str, rmcp::ErrorData> {
    let url = text(field, value, TEXT_CHARACTERS_MAX)?;
    match reqwest::Url::parse(url) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https") && parsed.host().is_some() => {
            Ok(url)
        }
        _ => Err(invalid(format!("{field}: \"{url}\" is not an http(s) URL"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_is_named_once_and_found_by_its_name() {
        let mut names: Vec<_> = NamedApi::ALL.iter().map(|api| api.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), NamedApi::ALL.len());
        for api in NamedApi::ALL {
            assert_eq!(NamedApi::from_name(api.name()), Some(api));
        }
        for router_tool in ["curl", "search_catalog", "get_balance"] {
            assert_eq!(NamedApi::from_name(router_tool), None);
        }
    }

    /// ChatGPT's review reads the hints as explicit booleans; every one of
    /// these tools spends money, so it says so.
    #[test]
    fn every_tool_declares_its_payment_in_its_hints() {
        for api in NamedApi::ALL {
            let tool = api.tool();
            let wire = serde_json::to_value(&tool).expect("tool serializes");
            let hints = &wire["annotations"];
            assert_eq!(hints["readOnlyHint"], json!(false), "{}", api.name());
            assert_eq!(hints["destructiveHint"], json!(true), "{}", api.name());
            assert_eq!(hints["idempotentHint"], json!(false), "{}", api.name());
            assert_eq!(hints["openWorldHint"], json!(true), "{}", api.name());
            assert_eq!(wire["title"], hints["title"], "{}: one title", api.name());
            assert!(api.description().contains("paid call"), "{}", api.name());
            assert_eq!(
                wire["inputSchema"]["type"],
                json!("object"),
                "{}",
                api.name()
            );
        }
    }

    #[test]
    fn each_tool_builds_its_providers_request() {
        let search = NamedApi::WebSearch
            .request(json!({ "query": " rust async " }))
            .expect("a query");
        assert_eq!(search.url, "https://api.exa.ai/search");
        assert_eq!(search.method.as_deref(), Some("POST"));
        assert!(search.body_file.is_none() && search.headers.is_none());
        let Some(BodyParam::Json(body)) = search.body else {
            panic!("a JSON body")
        };
        assert_eq!(
            body,
            json!({ "query": "rust async", "numResults": 5, "type": "auto" })
        );

        let translate = NamedApi::TranslateText
            .request(json!({ "text": "hello", "target_language": "ja", "source_language": "en" }))
            .expect("a translation");
        assert_eq!(
            translate.url,
            "https://translate.google.gateway-402.com/v3/projects/pay/locations/global:translateText"
        );
        let Some(BodyParam::Json(body)) = translate.body else {
            panic!("a JSON body")
        };
        assert_eq!(body["contents"], json!(["hello"]));
        assert_eq!(body["targetLanguageCode"], json!("ja"));
        assert_eq!(body["sourceLanguageCode"], json!("en"));

        let places = NamedApi::FindPlaces
            .request(json!({ "query": "coffee in Lisbon", "max_results": 3 }))
            .expect("a search");
        assert!(
            places
                .url
                .contains("places:searchText?fields=places.displayName,")
        );

        let image = NamedApi::ReadImageText
            .request(json!({ "image_url": "https://example.com/receipt.png" }))
            .expect("an image");
        let Some(BodyParam::Json(body)) = image.body else {
            panic!("a JSON body")
        };
        assert_eq!(
            body["requests"][0]["features"][0]["type"],
            json!("TEXT_DETECTION")
        );

        let address = NamedApi::ValidateAddress
            .request(json!({ "address_lines": ["1 Main St", "Springfield"], "region_code": "US" }))
            .expect("an address");
        let Some(BodyParam::Json(body)) = address.body else {
            panic!("a JSON body")
        };
        assert_eq!(body["address"]["regionCode"], json!("US"));

        let pages = NamedApi::ReadWebpage
            .request(json!({ "urls": ["https://example.com/a"] }))
            .expect("a page");
        assert_eq!(pages.url, "https://api.exa.ai/contents");
    }

    #[test]
    fn out_of_bounds_and_unknown_arguments_are_refused_before_any_request() {
        let refused = [
            (NamedApi::WebSearch, json!({ "query": "   " })),
            (
                NamedApi::WebSearch,
                json!({ "query": "x", "max_results": 0 }),
            ),
            (
                NamedApi::WebSearch,
                json!({ "query": "x", "max_results": 11 }),
            ),
            (
                NamedApi::WebSearch,
                json!({ "query": "x", "url": "https://evil.example" }),
            ),
            (
                NamedApi::WebSearch,
                json!({ "query": "x".repeat(TEXT_CHARACTERS_MAX + 1) }),
            ),
            (NamedApi::ReadWebpage, json!({ "urls": [] })),
            (
                NamedApi::ReadWebpage,
                json!({ "urls": ["file:///etc/passwd"] }),
            ),
            (
                NamedApi::ReadWebpage,
                json!({ "urls": vec!["https://a.example"; WEBPAGES_MAX + 1] }),
            ),
            (
                NamedApi::TranslateText,
                json!({ "text": "hi", "target_language": "es; rm" }),
            ),
            (
                NamedApi::TranslateText,
                json!({ "text": "x".repeat(TRANSLATION_CHARACTERS_MAX + 1), "target_language": "es" }),
            ),
            (
                NamedApi::FindPlaces,
                json!({ "query": "x", "max_results": PLACES_MAX + 1 }),
            ),
            (NamedApi::ReadImageText, json!({ "image_url": "not a url" })),
            (NamedApi::ValidateAddress, json!({ "address_lines": [] })),
            (
                NamedApi::ValidateAddress,
                json!({ "address_lines": ["a", "b", "c", "d", "e"] }),
            ),
        ];
        for (api, arguments) in refused {
            assert!(
                api.request(arguments.clone()).is_err(),
                "{}: {arguments}",
                api.name()
            );
        }
    }
}
