//! Provider token usage, normalized into disjoint billable buckets.
//!
//! Providers disagree on whether cached prompt tokens are part of the prompt
//! count: OpenAI, Gemini, DeepSeek and OpenRouter include them, Anthropic
//! reports them beside `input_tokens`. [`TokenCounts`] keeps the prompt total
//! plus its cache breakdown, and [`TokenCounts::billable`] partitions it over
//! the directions an endpoint prices, so every settlement path bills each
//! prompt token exactly once.

use pay_types::metering::MeterDirection;
use serde_json::Value;

/// Token usage reported by one response, or merged across a stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenCounts {
    /// Every prompt token, cached or not.
    pub prompt: Option<u64>,
    /// Prompt tokens served from the cache.
    pub cache_read: Option<u64>,
    /// Prompt tokens written to the cache, at any TTL.
    pub cache_write: Option<u64>,
    /// The part of `cache_write` with a one-hour TTL.
    pub cache_write_1h: Option<u64>,
    pub output: Option<u64>,
}

/// The cache buckets an endpoint prices on its own. A bucket that is not
/// priced folds into the next coarser one: 1h writes into writes, then any
/// cache bucket into input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PricedCacheBuckets {
    pub cache_read: bool,
    pub cache_write: bool,
    pub cache_write_1h: bool,
}

impl PricedCacheBuckets {
    pub fn from_directions(directions: impl IntoIterator<Item = MeterDirection>) -> Self {
        directions
            .into_iter()
            .fold(Self::default(), |mut priced, direction| {
                match direction {
                    MeterDirection::CacheRead => priced.cache_read = true,
                    MeterDirection::CacheWrite => priced.cache_write = true,
                    MeterDirection::CacheWrite1h => priced.cache_write_1h = true,
                    // These dimensions do not split the prompt cache.
                    MeterDirection::Input
                    | MeterDirection::Output
                    | MeterDirection::Usage
                    | MeterDirection::Storage => {}
                }
                priced
            })
    }
}

impl TokenCounts {
    /// Usage from one provider JSON document: a whole response body or one
    /// stream event.
    pub fn from_provider_json(json: &Value) -> Self {
        let mut counts = Self::default();
        for usage in [
            json.get("usage"),
            json.pointer("/response/usage"),
            json.pointer("/message/usage"),
        ]
        .into_iter()
        .flatten()
        .filter(|usage| usage.is_object())
        {
            counts.merge(&usage_object(usage));
        }
        if let Some(metadata) = json.get("usageMetadata") {
            counts.merge(&gemini_usage_metadata(metadata));
        }
        counts
    }

    /// Fold in a later observation. Stream usage is cumulative, and providers
    /// may report prompt and output in different events, so each count keeps
    /// its highest observation.
    pub fn merge(&mut self, other: &Self) {
        fn max(slot: &mut Option<u64>, value: Option<u64>) {
            if let Some(value) = value {
                *slot = Some(slot.map_or(value, |current| current.max(value)));
            }
        }
        max(&mut self.prompt, other.prompt);
        max(&mut self.cache_read, other.cache_read);
        max(&mut self.cache_write, other.cache_write);
        max(&mut self.cache_write_1h, other.cache_write_1h);
        max(&mut self.output, other.output);
    }

    pub fn is_empty(&self) -> bool {
        self.prompt.is_none() && self.output.is_none()
    }

    /// Tokens to bill on `direction` given the cache buckets priced beside
    /// it. `None` when the response did not report the count; cache buckets
    /// of a reported prompt default to zero.
    pub fn billable(&self, direction: MeterDirection, priced: PricedCacheBuckets) -> Option<u64> {
        if direction == MeterDirection::Output {
            return self.output;
        }
        let prompt = self.prompt?;
        let read = self.cache_read.unwrap_or(0).min(prompt);
        let write = self.cache_write.unwrap_or(0).min(prompt - read);
        let write_1h = self.cache_write_1h.unwrap_or(0).min(write);
        let write_5m = write - write_1h;

        let mut input = prompt - read - write;
        let mut billed_read = 0;
        let mut billed_write = 0;
        let mut billed_write_1h = 0;
        if priced.cache_read {
            billed_read = read;
        } else {
            input += read;
        }
        if priced.cache_write_1h {
            billed_write_1h = write_1h;
        } else if priced.cache_write {
            billed_write += write_1h;
        } else {
            input += write_1h;
        }
        if priced.cache_write {
            billed_write += write_5m;
        } else {
            input += write_5m;
        }
        assert_eq!(input + billed_read + billed_write + billed_write_1h, prompt);
        assert!(write_1h <= write);
        match direction {
            MeterDirection::Input => Some(input),
            MeterDirection::CacheRead => Some(billed_read),
            MeterDirection::CacheWrite => Some(billed_write),
            MeterDirection::CacheWrite1h => Some(billed_write_1h),
            MeterDirection::Output | MeterDirection::Usage | MeterDirection::Storage => None,
        }
    }
}

fn u64_at(value: &Value, pointer: &str) -> Option<u64> {
    value.pointer(pointer).and_then(Value::as_u64)
}

/// An OpenAI-, Anthropic-, DeepSeek- or OpenRouter-style `usage` object.
fn usage_object(usage: &Value) -> TokenCounts {
    let output = u64_at(usage, "/completion_tokens").or_else(|| u64_at(usage, "/output_tokens"));
    // Anthropic splits cache writes by TTL under `cache_creation`.
    let write_1h = u64_at(usage, "/cache_creation/ephemeral_1h_input_tokens");
    let write = u64_at(usage, "/cache_creation_input_tokens").or_else(|| {
        let ttl = usage.get("cache_creation")?;
        let five_minutes = u64_at(ttl, "/ephemeral_5m_input_tokens");
        let one_hour = u64_at(ttl, "/ephemeral_1h_input_tokens");
        (five_minutes.is_some() || one_hour.is_some()).then(|| {
            five_minutes
                .unwrap_or(0)
                .saturating_add(one_hour.unwrap_or(0))
        })
    });

    if let Some(prompt) = u64_at(usage, "/prompt_tokens") {
        // Chat Completions: `prompt_tokens` already counts cached tokens.
        return TokenCounts {
            prompt: Some(prompt),
            cache_read: u64_at(usage, "/prompt_tokens_details/cached_tokens")
                .or_else(|| u64_at(usage, "/prompt_cache_hit_tokens"))
                .or_else(|| u64_at(usage, "/cache_read_input_tokens")),
            cache_write: u64_at(usage, "/prompt_tokens_details/cache_write_tokens").or(write),
            cache_write_1h: write_1h,
            output,
        };
    }
    let Some(input) = u64_at(usage, "/input_tokens") else {
        return TokenCounts {
            output,
            ..TokenCounts::default()
        };
    };
    if usage.get("input_tokens_details").is_some() {
        // Responses: `input_tokens` already counts cached tokens.
        return TokenCounts {
            prompt: Some(input),
            cache_read: u64_at(usage, "/input_tokens_details/cached_tokens"),
            cache_write: None,
            cache_write_1h: None,
            output,
        };
    }
    // Anthropic: cache reads and writes are reported beside `input_tokens`.
    let read = u64_at(usage, "/cache_read_input_tokens");
    TokenCounts {
        prompt: Some(
            input
                .saturating_add(read.unwrap_or(0))
                .saturating_add(write.unwrap_or(0)),
        ),
        cache_read: read,
        cache_write: write,
        cache_write_1h: write_1h,
        output,
    }
}

/// Gemini `usageMetadata`. `promptTokenCount` counts cached content; tool-use
/// prompts and thoughts are reported beside it and bill as input and output.
fn gemini_usage_metadata(metadata: &Value) -> TokenCounts {
    let Some(prompt) = u64_at(metadata, "/promptTokenCount") else {
        return TokenCounts::default();
    };
    let tool_prompt = u64_at(metadata, "/toolUsePromptTokenCount").unwrap_or(0);
    let candidates = u64_at(metadata, "/candidatesTokenCount").unwrap_or(0);
    let thoughts = u64_at(metadata, "/thoughtsTokenCount").unwrap_or(0);
    let derived = u64_at(metadata, "/totalTokenCount")
        .map(|total| total.saturating_sub(prompt).saturating_sub(tool_prompt))
        .unwrap_or(0);
    TokenCounts {
        prompt: Some(prompt.saturating_add(tool_prompt)),
        cache_read: u64_at(metadata, "/cachedContentTokenCount"),
        cache_write: None,
        cache_write_1h: None,
        output: Some(candidates.saturating_add(thoughts).max(derived)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ALL: PricedCacheBuckets = PricedCacheBuckets {
        cache_read: true,
        cache_write: true,
        cache_write_1h: true,
    };
    const NONE: PricedCacheBuckets = PricedCacheBuckets {
        cache_read: false,
        cache_write: false,
        cache_write_1h: false,
    };
    const PROMPT_DIRECTIONS: [MeterDirection; 4] = [
        MeterDirection::Input,
        MeterDirection::CacheRead,
        MeterDirection::CacheWrite,
        MeterDirection::CacheWrite1h,
    ];

    fn bill(counts: &TokenCounts, priced: PricedCacheBuckets) -> [u64; 4] {
        PROMPT_DIRECTIONS.map(|direction| counts.billable(direction, priced).unwrap())
    }

    #[test]
    fn anthropic_cache_tokens_are_part_of_the_prompt() {
        let counts = TokenCounts::from_provider_json(&json!({
            "usage": {
                "input_tokens": 10,
                "cache_read_input_tokens": 1000,
                "cache_creation_input_tokens": 300,
                "cache_creation": {
                    "ephemeral_5m_input_tokens": 100,
                    "ephemeral_1h_input_tokens": 200
                },
                "output_tokens": 7
            }
        }));
        assert_eq!(counts.prompt, Some(1310));
        assert_eq!(bill(&counts, ALL), [10, 1000, 100, 200]);
        // Regression: unpriced cache tokens used to go unbilled entirely.
        assert_eq!(bill(&counts, NONE), [1310, 0, 0, 0]);
        assert_eq!(counts.billable(MeterDirection::Output, NONE), Some(7));
    }

    #[test]
    fn anthropic_stream_merges_message_start_and_delta() {
        let mut counts = TokenCounts::from_provider_json(&json!({
            "type": "message_start",
            "message": {"usage": {
                "input_tokens": 5,
                "cache_read_input_tokens": 40,
                "output_tokens": 1
            }}
        }));
        counts.merge(&TokenCounts::from_provider_json(&json!({
            "type": "message_delta",
            "usage": {"output_tokens": 12}
        })));
        assert_eq!(counts.prompt, Some(45));
        assert_eq!(counts.cache_read, Some(40));
        assert_eq!(counts.output, Some(12));
    }

    #[test]
    fn openai_chat_cached_tokens_are_inside_the_prompt() {
        let counts = TokenCounts::from_provider_json(&json!({
            "usage": {
                "prompt_tokens": 2000,
                "completion_tokens": 50,
                "prompt_tokens_details": {"cached_tokens": 1536}
            }
        }));
        assert_eq!(bill(&counts, NONE), [2000, 0, 0, 0]);
        assert_eq!(bill(&counts, ALL), [464, 1536, 0, 0]);
    }

    #[test]
    fn openai_responses_cached_tokens_are_inside_the_prompt() {
        let counts = TokenCounts::from_provider_json(&json!({
            "type": "response.completed",
            "response": {"usage": {
                "input_tokens": 900,
                "input_tokens_details": {"cached_tokens": 800},
                "output_tokens": 20,
                "output_tokens_details": {"reasoning_tokens": 15}
            }}
        }));
        assert_eq!(bill(&counts, ALL), [100, 800, 0, 0]);
        assert_eq!(counts.output, Some(20));
    }

    #[test]
    fn deepseek_and_openrouter_cache_fields() {
        let deepseek = TokenCounts::from_provider_json(&json!({
            "usage": {"prompt_tokens": 100, "prompt_cache_hit_tokens": 60,
                      "prompt_cache_miss_tokens": 40, "completion_tokens": 1}
        }));
        assert_eq!(bill(&deepseek, ALL), [40, 60, 0, 0]);
        let openrouter = TokenCounts::from_provider_json(&json!({
            "usage": {"prompt_tokens": 100, "completion_tokens": 1,
                      "prompt_tokens_details": {"cached_tokens": 30, "cache_write_tokens": 50}}
        }));
        assert_eq!(bill(&openrouter, ALL), [20, 30, 50, 0]);
    }

    #[test]
    fn gemini_cached_content_and_tool_prompt() {
        let counts = TokenCounts::from_provider_json(&json!({
            "usageMetadata": {
                "promptTokenCount": 1000,
                "cachedContentTokenCount": 750,
                "toolUsePromptTokenCount": 25,
                "candidatesTokenCount": 40,
                "thoughtsTokenCount": 60,
                "totalTokenCount": 1125
            }
        }));
        assert_eq!(bill(&counts, ALL), [275, 750, 0, 0]);
        assert_eq!(counts.output, Some(100));
    }

    #[test]
    fn unpriced_one_hour_writes_fold_into_cache_write() {
        let counts = TokenCounts {
            prompt: Some(100),
            cache_write: Some(60),
            cache_write_1h: Some(40),
            ..TokenCounts::default()
        };
        let writes = PricedCacheBuckets {
            cache_write: true,
            ..NONE
        };
        assert_eq!(bill(&counts, writes), [40, 0, 60, 0]);
    }

    /// Every pricing combination bills each prompt token exactly once, even
    /// when a provider reports a cache breakdown larger than its prompt.
    #[test]
    fn partition_bills_the_prompt_exactly_once() {
        let samples = [
            (1310, 1000, 300, 200),
            (100, 0, 0, 0),
            (100, 150, 0, 0),
            (100, 60, 80, 90),
            (0, 5, 5, 5),
            (u64::MAX, u64::MAX, u64::MAX, u64::MAX),
        ];
        for (prompt, read, write, write_1h) in samples {
            let counts = TokenCounts {
                prompt: Some(prompt),
                cache_read: Some(read),
                cache_write: Some(write),
                cache_write_1h: Some(write_1h),
                output: None,
            };
            for mask in 0..8u8 {
                let priced = PricedCacheBuckets {
                    cache_read: mask & 1 != 0,
                    cache_write: mask & 2 != 0,
                    cache_write_1h: mask & 4 != 0,
                };
                let total: u64 = bill(&counts, priced).iter().sum();
                assert_eq!(total, prompt, "{counts:?} {priced:?}");
            }
        }
    }

    #[test]
    fn unreported_prompt_is_missing_not_zero() {
        let counts = TokenCounts::from_provider_json(&json!({"usage": {"output_tokens": 3}}));
        for direction in PROMPT_DIRECTIONS {
            assert_eq!(counts.billable(direction, ALL), None);
        }
        assert_eq!(counts.billable(MeterDirection::Output, ALL), Some(3));
    }

    /// Every provider usage path a meter may name is one the parser reads,
    /// so a spec that names it bills what the parser counts.
    #[test]
    fn provider_usage_paths_are_parsed() {
        let fixtures = [
            (
                "/usage/prompt_tokens",
                json!({"usage": {"prompt_tokens": 7}}),
            ),
            ("/usage/input_tokens", json!({"usage": {"input_tokens": 7}})),
            (
                "/response/usage/input_tokens",
                json!({"response": {"usage": {"input_tokens": 7}}}),
            ),
            (
                "/message/usage/input_tokens",
                json!({"message": {"usage": {"input_tokens": 7}}}),
            ),
            (
                "/usageMetadata/promptTokenCount",
                json!({"usageMetadata": {"promptTokenCount": 7}}),
            ),
            (
                "/usage/completion_tokens",
                json!({"usage": {"completion_tokens": 7}}),
            ),
            (
                "/usage/output_tokens",
                json!({"usage": {"output_tokens": 7}}),
            ),
            (
                "/response/usage/output_tokens",
                json!({"response": {"usage": {"output_tokens": 7}}}),
            ),
            (
                "/message/usage/output_tokens",
                json!({"message": {"usage": {"output_tokens": 7}}}),
            ),
            (
                "/usageMetadata/candidatesTokenCount",
                json!({"usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 7}}),
            ),
            (
                "/usage/prompt_tokens_details/cached_tokens",
                json!({"usage": {"prompt_tokens": 9, "prompt_tokens_details": {"cached_tokens": 7}}}),
            ),
            (
                "/usage/input_tokens_details/cached_tokens",
                json!({"usage": {"input_tokens": 9, "input_tokens_details": {"cached_tokens": 7}}}),
            ),
            (
                "/response/usage/input_tokens_details/cached_tokens",
                json!({"response": {"usage": {"input_tokens": 9, "input_tokens_details": {"cached_tokens": 7}}}}),
            ),
            (
                "/usage/cache_read_input_tokens",
                json!({"usage": {"input_tokens": 1, "cache_read_input_tokens": 7}}),
            ),
            (
                "/message/usage/cache_read_input_tokens",
                json!({"message": {"usage": {"input_tokens": 1, "cache_read_input_tokens": 7}}}),
            ),
            (
                "/usage/prompt_cache_hit_tokens",
                json!({"usage": {"prompt_tokens": 9, "prompt_cache_hit_tokens": 7}}),
            ),
            (
                "/usageMetadata/cachedContentTokenCount",
                json!({"usageMetadata": {"promptTokenCount": 9, "cachedContentTokenCount": 7}}),
            ),
            (
                "/usage/cache_creation_input_tokens",
                json!({"usage": {"input_tokens": 1, "cache_creation_input_tokens": 7}}),
            ),
            (
                "/message/usage/cache_creation_input_tokens",
                json!({"message": {"usage": {"input_tokens": 1, "cache_creation_input_tokens": 7}}}),
            ),
            (
                "/usage/prompt_tokens_details/cache_write_tokens",
                json!({"usage": {"prompt_tokens": 9, "prompt_tokens_details": {"cache_write_tokens": 7}}}),
            ),
            (
                "/usage/cache_creation/ephemeral_1h_input_tokens",
                json!({"usage": {"input_tokens": 1, "cache_creation_input_tokens": 7,
                                 "cache_creation": {"ephemeral_1h_input_tokens": 7}}}),
            ),
            (
                "/message/usage/cache_creation/ephemeral_1h_input_tokens",
                json!({"message": {"usage": {"input_tokens": 1, "cache_creation_input_tokens": 7,
                                             "cache_creation": {"ephemeral_1h_input_tokens": 7}}}}),
            ),
        ];
        let directions = PROMPT_DIRECTIONS
            .into_iter()
            .chain([MeterDirection::Output]);
        for direction in directions {
            for path in direction.provider_usage_paths() {
                let (_, body) = fixtures
                    .iter()
                    .find(|(fixture, _)| fixture == path)
                    .unwrap_or_else(|| panic!("no fixture for {path}"));
                let counts = TokenCounts::from_provider_json(body);
                assert_eq!(
                    counts.billable(direction, ALL),
                    Some(7),
                    "{path}: {counts:?}"
                );
            }
        }
    }
}
