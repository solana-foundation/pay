//! The MCP hosts that connect to pay-connect, and how each one authenticates.
//!
//! Every host is an OAuth client of this server, so the protocol is one:
//! discovery, registration, PKCE, tokens. What differs per host is the
//! shape around it: which redirect URIs it registers (a custom scheme for
//! a desktop app, a fixed HTTPS callback for a web host, loopback for a
//! CLI), and the quirks that decide whether the flow can finish at all.
//! Those live here as data, so adding a host is one entry and the OAuth
//! server never grows a special case.
//!
//! Redirect policy: `https://` anywhere and `http://` on loopback are
//! always allowed (RFC 8252). A custom scheme is allowed only when a
//! profile lists it, since an unknown scheme could belong to anything on
//! the user's machine.

use url::Url;

/// One kind of redirect URI a host registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redirect {
    /// This exact URI.
    Exact(&'static str),
    /// Any URI starting with this (hosts that mint a per-connector path).
    Prefix(&'static str),
    /// `http://localhost:<any port><path>` or `127.0.0.1`; CLIs and desktop
    /// apps bind an ephemeral port.
    Loopback { path: &'static str },
    /// A custom scheme such as `cursor://…`, allowed only because a known
    /// host uses it.
    Scheme(&'static str),
}

impl Redirect {
    fn matches(self, url: &Url) -> bool {
        match self {
            Redirect::Exact(exact) => {
                url.as_str().trim_end_matches('/') == exact.trim_end_matches('/')
            }
            Redirect::Prefix(prefix) => url.as_str().starts_with(prefix),
            Redirect::Loopback { path } => is_loopback(url) && url.path() == path,
            Redirect::Scheme(scheme) => url.scheme() == scheme,
        }
    }
}

/// What a host can and cannot do, as observed. Informational for the
/// consent page and the logs; the OAuth server behaves the same for all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quirks {
    /// Registers itself with RFC 7591 rather than needing a pre-issued id.
    pub dynamic_registration: bool,
    /// Can attach a static `Authorization` header from its configuration.
    pub static_header: bool,
    /// Has been seen finishing the authorization-code flow end to end.
    pub completes_oauth: bool,
}

/// What a host's connector directory lets this connector's tools reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolScope {
    /// No requirement beyond the connector's own safety rules.
    General,
    /// The directory does not accept a general-purpose tool (fetch any
    /// address, run any code) in a scoped product, so tools stay within
    /// Pay's own product: `curl` only calls APIs in Pay's catalog. Claude's
    /// directory asked for this when it reviewed the pay.sh plugin.
    ProductOnly,
    /// Each operation the model can run is its own tool, exposed upfront:
    /// one tool per curated paid API instead of `curl` and the catalog
    /// tools. ChatGPT's review asked for this; the named tools' requests
    /// are also held to Pay's catalog, as under [`Self::ProductOnly`].
    NamedApisOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostProfile {
    pub id: &'static str,
    pub display_name: &'static str,
    /// What this host's connector directory lets the tools reach.
    pub tool_scope: ToolScope,
    /// `client_name` values the host registers under.
    client_names: &'static [&'static str],
    /// Callbacks that identify this host.
    redirects: &'static [Redirect],
    /// Callbacks this host may also register, which do not identify it
    /// because another host registers them too.
    also_accepts: &'static [Redirect],
    pub quirks: Quirks,
}

impl HostProfile {
    /// Whether a code sent to `uri` stays with this host: one of its own
    /// callbacks, or loopback on the user's machine.
    fn accepts_redirect(&self, uri: &Url) -> bool {
        is_loopback(uri)
            || self
                .redirects
                .iter()
                .chain(self.also_accepts)
                .any(|r| r.matches(uri))
    }

    /// A name or callback claims a profile only when every registered
    /// callback belongs to it; a known name beside a foreign callback is
    /// generic.
    fn claims(&self, client_name: Option<&str>, redirect_uris: &[Url]) -> bool {
        if redirect_uris.is_empty() || !redirect_uris.iter().all(|u| self.accepts_redirect(u)) {
            return false;
        }
        let by_name = client_name
            .map(|n| {
                self.client_names
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(n.trim()))
            })
            .unwrap_or(false);
        let by_redirect = redirect_uris.iter().any(|u| {
            self.redirects
                .iter()
                .any(|r| !matches!(r, Redirect::Loopback { .. }) && r.matches(u))
        });
        by_name || by_redirect
    }
}

/// Where Cursor's cloud agents, and Grok Bot on top of them, receive codes.
const CURSOR_CLOUD_CALLBACK: &str = "https://www.cursor.com/agents/mcp/oauth/callback";

/// The hosts pay-connect knows, in the order they are tried. A host that
/// matches none is `GENERIC`, served exactly like the others.
pub static HOSTS: &[HostProfile] = &[
    HostProfile {
        id: "grok",
        display_name: "Grok",
        tool_scope: ToolScope::General,
        client_names: &["Grok"],
        redirects: &[
            Redirect::Exact("https://grok.com/connectors-oauth-exchange-code/"),
            Redirect::Exact("https://grok.com/connectors/oauth/callback"),
        ],
        also_accepts: &[],
        // Observed 2026-09-17: registers, then never opens the
        // authorization endpoint, and sends no header from its dialog.
        quirks: Quirks {
            dynamic_registration: true,
            static_header: false,
            completes_oauth: false,
        },
    },
    // Grok Bot (SpaceXAI and Cursor) runs on Cursor's cloud agents: it
    // registers as "Cursor", with user agent `Cursor/1.0.0`, and Cursor's
    // cloud-agent callback (observed 2026-12-16). Nothing else in the
    // registration tells it apart, so that callback is shown as Grok Bot,
    // Cursor's own cloud agents included; Cursor's desktop app, which uses
    // `cursor://` and loopback without that callback, stays "Cursor".
    HostProfile {
        id: "grok-bot",
        display_name: "Grok Bot",
        tool_scope: ToolScope::General,
        client_names: &[],
        redirects: &[Redirect::Exact(CURSOR_CLOUD_CALLBACK)],
        also_accepts: &[Redirect::Scheme("cursor")],
        quirks: Quirks {
            dynamic_registration: true,
            static_header: false,
            completes_oauth: true,
        },
    },
    // Meta's Muse: its app registers as "Muse" with Meta's agent callback
    // (observed 2026-12-16).
    HostProfile {
        id: "muse",
        display_name: "Muse",
        tool_scope: ToolScope::General,
        client_names: &["Muse"],
        redirects: &[Redirect::Exact(
            "https://agent.meta.ai/api/hatch/oauth/callback",
        )],
        also_accepts: &[],
        quirks: Quirks {
            dynamic_registration: true,
            static_header: false,
            completes_oauth: true,
        },
    },
    HostProfile {
        id: "claude",
        display_name: "Claude",
        tool_scope: ToolScope::ProductOnly,
        client_names: &["Claude", "claude.ai", "Claude Web"],
        redirects: &[Redirect::Exact("https://claude.ai/api/mcp/auth_callback")],
        also_accepts: &[],
        quirks: Quirks {
            dynamic_registration: true,
            static_header: false,
            completes_oauth: true,
        },
    },
    HostProfile {
        id: "chatgpt",
        display_name: "ChatGPT",
        tool_scope: ToolScope::NamedApisOnly,
        // Not "Codex": Codex CLI registers under that name with a loopback
        // callback. Codex through ChatGPT is recognised by ChatGPT's own
        // callbacks below.
        client_names: &["ChatGPT", "OpenAI"],
        redirects: &[
            Redirect::Exact("https://chatgpt.com/connector_platform_oauth_redirect"),
            Redirect::Prefix("https://chatgpt.com/connector/oauth/"),
        ],
        also_accepts: &[],
        quirks: Quirks {
            dynamic_registration: true,
            static_header: false,
            completes_oauth: true,
        },
    },
    HostProfile {
        id: "cursor",
        display_name: "Cursor",
        tool_scope: ToolScope::General,
        client_names: &["Cursor", "Cursor Agents"],
        redirects: &[
            Redirect::Exact(CURSOR_CLOUD_CALLBACK),
            Redirect::Scheme("cursor"),
        ],
        also_accepts: &[],
        quirks: Quirks {
            dynamic_registration: true,
            static_header: true,
            completes_oauth: true,
        },
    },
    HostProfile {
        id: "claude-code",
        display_name: "Claude Code",
        tool_scope: ToolScope::ProductOnly,
        client_names: &["Claude Code", "claude-code"],
        redirects: &[
            Redirect::Loopback { path: "/callback" },
            // Claude Desktop through mcp-remote.
            Redirect::Loopback {
                path: "/oauth/callback",
            },
        ],
        also_accepts: &[],
        quirks: Quirks {
            dynamic_registration: true,
            static_header: true,
            completes_oauth: true,
        },
    },
    HostProfile {
        id: "codex",
        display_name: "Codex CLI",
        tool_scope: ToolScope::General,
        client_names: &["Codex CLI", "codex"],
        redirects: &[Redirect::Loopback {
            path: "/auth/callback",
        }],
        also_accepts: &[],
        quirks: Quirks {
            dynamic_registration: true,
            static_header: true,
            completes_oauth: true,
        },
    },
];

/// Any other public client.
pub static GENERIC: HostProfile = HostProfile {
    id: "generic",
    display_name: "An MCP client",
    tool_scope: ToolScope::General,
    client_names: &[],
    redirects: &[],
    also_accepts: &[],
    quirks: Quirks {
        dynamic_registration: true,
        static_header: false,
        completes_oauth: true,
    },
};

fn is_loopback(url: &Url) -> bool {
    url.scheme() == "http"
        && matches!(
            url.host_str(),
            Some("127.0.0.1") | Some("localhost") | Some("[::1]")
        )
}

/// Whether a host may register `uri` as a redirect.
pub fn redirect_allowed(uri: &str) -> Result<Url, &'static str> {
    let url = Url::parse(uri).map_err(|_| "not a URL")?;
    if url.fragment().is_some() {
        return Err("must not have a fragment");
    }
    match url.scheme() {
        "https" => Ok(url),
        "http" if is_loopback(&url) => Ok(url),
        "http" => Err("http is only allowed on loopback"),
        scheme => {
            let known = HOSTS
                .iter()
                .flat_map(|h| h.redirects.iter().chain(h.also_accepts))
                .any(|r| matches!(r, Redirect::Scheme(s) if *s == scheme));
            if known {
                Ok(url)
            } else {
                Err("custom schemes are only allowed for known hosts")
            }
        }
    }
}

/// The profile a registration belongs to, by name or by redirect URI.
/// Loopback redirects are too generic to identify a host on their own.
pub fn identify(client_name: Option<&str>, redirect_uris: &[String]) -> &'static HostProfile {
    let urls: Vec<Url> = redirect_uris
        .iter()
        .filter_map(|u| Url::parse(u).ok())
        .collect();
    HOSTS
        .iter()
        .find(|h| h.claims(client_name, &urls))
        .unwrap_or(&GENERIC)
}

pub fn by_id(id: &str) -> &'static HostProfile {
    HOSTS.iter().find(|h| h.id == id).unwrap_or(&GENERIC)
}

/// The profile `host_id` names, only if `redirect_uri` is bound to it.
pub fn verified(host_id: &str, redirect_uri: &str) -> &'static HostProfile {
    let host = by_id(host_id);
    match Url::parse(redirect_uri) {
        Ok(url) if host.accepts_redirect(&url) => host,
        _ => &GENERIC,
    }
}

/// Whether `name` is what a known host calls itself, so showing it for an
/// unverified client would impersonate that host.
pub fn names_known_host(name: &str) -> bool {
    let name = name.trim();
    HOSTS.iter().any(|h| {
        h.display_name.eq_ignore_ascii_case(name)
            || h.id.eq_ignore_ascii_case(name)
            || h.client_names.iter().any(|c| c.eq_ignore_ascii_case(name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uris(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn known_hosts_are_recognised_by_redirect_or_name() {
        assert_eq!(
            identify(
                None,
                &uris(&["https://grok.com/connectors-oauth-exchange-code/"])
            )
            .id,
            "grok"
        );
        assert_eq!(
            identify(
                Some("grok"),
                &uris(&["https://grok.com/connectors/oauth/callback"])
            )
            .id,
            "grok",
            "name match is case-insensitive"
        );
        assert_eq!(
            identify(Some("grok"), &uris(&["http://127.0.0.1:4000/cb"])).id,
            "grok",
            "loopback keeps the code on the user's machine"
        );
        assert_eq!(
            identify(None, &uris(&["https://claude.ai/api/mcp/auth_callback"])).id,
            "claude"
        );
        assert_eq!(
            identify(None, &uris(&["https://chatgpt.com/connector/oauth/abc123"])).id,
            "chatgpt"
        );
        assert_eq!(
            identify(
                Some("Anysphere"),
                &uris(&[
                    "cursor://anysphere.cursor-mcp/oauth/callback",
                    "http://localhost:8787/callback"
                ])
            )
            .id,
            "cursor"
        );
        assert_eq!(
            identify(
                Some("Codex CLI"),
                &uris(&["http://localhost:1455/auth/callback"])
            )
            .id,
            "codex"
        );
        // Loopback alone does not name a host.
        assert_eq!(
            identify(None, &uris(&["http://localhost:3000/callback"])).id,
            "generic"
        );
        assert_eq!(
            identify(Some("Some Agent"), &uris(&["https://agent.example/cb"])).id,
            "generic"
        );
        assert_eq!(by_id("claude").display_name, "Claude");
        assert_eq!(by_id("nope").id, "generic");
    }

    #[test]
    fn known_names_beside_foreign_callbacks_are_generic() {
        for name in ["ChatGPT", "Claude", "grok", "Cursor", "Claude Code"] {
            assert_eq!(
                identify(Some(name), &uris(&["https://attacker.example/callback"])).id,
                "generic",
                "{name}"
            );
        }
        // One foreign callback among genuine ones still taints the set.
        assert_eq!(
            identify(
                Some("ChatGPT"),
                &uris(&[
                    "https://chatgpt.com/connector_platform_oauth_redirect",
                    "https://attacker.example/callback"
                ])
            )
            .id,
            "generic"
        );
        // Lookalike origins do not match an exact or prefix callback.
        for uri in [
            "https://chatgpt.com.attacker.example/connector/oauth/x",
            "https://claude.ai.attacker.example/api/mcp/auth_callback",
            "https://claude.ai/api/mcp/auth_callback/../../evil",
        ] {
            assert_eq!(identify(None, &uris(&[uri])).id, "generic", "{uri}");
        }
        assert_eq!(identify(Some("ChatGPT"), &[]).id, "generic");
    }

    #[test]
    fn verified_binds_the_profile_to_the_chosen_callback() {
        assert_eq!(
            verified("claude", "https://claude.ai/api/mcp/auth_callback").id,
            "claude"
        );
        assert_eq!(verified("claude", "http://localhost:9/cb").id, "claude");
        assert_eq!(
            verified("claude", "https://attacker.example/callback").id,
            "generic"
        );
        assert_eq!(verified("claude", "not a url").id, "generic");
        assert_eq!(
            verified("generic", "https://agent.example/cb").id,
            "generic"
        );
        assert!(names_known_host(" chatgpt ") && names_known_host("Claude Web"));
        assert!(!names_known_host("Some Agent"));
    }

    #[test]
    fn redirect_policy() {
        assert!(redirect_allowed("https://grok.com/cb").is_ok());
        assert!(redirect_allowed("http://localhost:3000/cb").is_ok());
        assert!(redirect_allowed("http://127.0.0.1:1455/auth/callback").is_ok());
        assert!(redirect_allowed("http://[::1]:3000/cb").is_ok());
        assert!(
            redirect_allowed("cursor://anysphere.cursor-mcp/oauth/callback").is_ok(),
            "a known host's scheme"
        );
        assert_eq!(
            redirect_allowed("grokbot://callback").unwrap_err(),
            "custom schemes are only allowed for known hosts"
        );
        assert_eq!(
            redirect_allowed("http://grok.com/cb").unwrap_err(),
            "http is only allowed on loopback"
        );
        assert!(redirect_allowed("https://grok.com/cb#frag").is_err());
        assert!(redirect_allowed("nope").is_err());
    }

    #[test]
    fn cursor_cloud_callback_is_grok_bot_and_desktop_stays_cursor() {
        let cloud = "https://www.cursor.com/agents/mcp/oauth/callback";
        let desktop = "cursor://anysphere.cursor-mcp/oauth/callback";
        let loopback = "http://localhost:8787/callback";
        // What Grok Bot sends: Cursor's name and Cursor's cloud callback.
        for set in [
            vec![cloud],
            vec![cloud, loopback],
            vec![cloud, desktop],
            vec![cloud, desktop, loopback],
        ] {
            assert_eq!(
                identify(Some("Cursor"), &uris(&set)).id,
                "grok-bot",
                "{set:?}"
            );
            assert_eq!(identify(None, &uris(&set)).id, "grok-bot", "{set:?}");
        }
        assert_eq!(by_id("grok-bot").display_name, "Grok Bot");
        // Cursor's desktop app never registers the cloud callback.
        assert_eq!(
            identify(Some("Cursor"), &uris(&[desktop, loopback])).id,
            "cursor"
        );
        assert_eq!(identify(None, &uris(&[desktop])).id, "cursor");
        // A foreign callback beside the cloud one is no known host.
        assert_eq!(
            identify(
                Some("Cursor"),
                &uris(&[cloud, "https://attacker.example/cb"])
            )
            .id,
            "generic"
        );
        // Connections approved before the remap keep verifying as Cursor.
        assert_eq!(verified("cursor", cloud).id, "cursor");
        assert_eq!(verified("grok-bot", cloud).id, "grok-bot");
        assert_eq!(verified("grok-bot", desktop).id, "grok-bot");
        assert_eq!(
            verified("grok-bot", "https://attacker.example/cb").id,
            "generic"
        );
        // An unverified client cannot borrow the name.
        assert!(names_known_host("Grok Bot") && names_known_host("grok-bot"));
    }

    #[test]
    fn muse_is_recognised_by_its_callback() {
        let callback = "https://agent.meta.ai/api/hatch/oauth/callback";
        assert_eq!(identify(Some("Muse"), &uris(&[callback])).id, "muse");
        assert_eq!(identify(None, &uris(&[callback])).id, "muse");
        assert_eq!(by_id("muse").display_name, "Muse");
        // The name alone, beside someone else's callback, is no known host.
        assert_eq!(
            identify(Some("Muse"), &uris(&["https://attacker.example/cb"])).id,
            "generic"
        );
    }

    /// Hosts whose directory reviews the connector and refuses a
    /// general-purpose tool, and what each requires.
    const DIRECTORY_REVIEWED: &[(&str, ToolScope)] = &[
        ("claude", ToolScope::ProductOnly),
        ("claude-code", ToolScope::ProductOnly),
        ("chatgpt", ToolScope::NamedApisOnly),
    ];

    /// Codex CLI registers as "Codex" with a loopback callback and keeps
    /// general access; the same name with ChatGPT's callback is ChatGPT.
    #[test]
    fn codex_is_chatgpt_only_with_chatgpt_callbacks() {
        let loopback = "http://127.0.0.1:53682/auth/callback";
        let chatgpt = "https://chatgpt.com/connector_platform_oauth_redirect";
        assert_eq!(identify(Some("Codex"), &uris(&[loopback])).id, "codex");
        assert_eq!(identify(Some("Codex CLI"), &uris(&[loopback])).id, "codex");
        assert_eq!(identify(Some("Codex"), &uris(&[chatgpt])).id, "chatgpt");
        assert_eq!(identify(None, &uris(&[chatgpt])).id, "chatgpt");
        assert_eq!(identify(Some("ChatGPT"), &uris(&[chatgpt])).id, "chatgpt");
    }

    #[test]
    fn only_directory_reviewed_hosts_keep_tools_within_pay() {
        // Claude on the web and desktop, and Claude Code (and Claude Desktop
        // through mcp-remote): Claude's directory reviews them all. ChatGPT
        // (and Codex through it): OpenAI's plugin review.
        for (id, scope) in DIRECTORY_REVIEWED {
            assert_eq!(by_id(id).tool_scope, *scope, "{id}");
        }
        let reviewed = |id: &str| {
            DIRECTORY_REVIEWED
                .iter()
                .any(|(reviewed, _)| *reviewed == id)
        };
        for host in HOSTS.iter().filter(|h| !reviewed(h.id)) {
            assert_eq!(host.tool_scope, ToolScope::General, "{}", host.id);
        }
        assert_eq!(GENERIC.tool_scope, ToolScope::General);
        assert_eq!(by_id("cli").tool_scope, ToolScope::General);
    }

    #[test]
    fn grok_is_marked_as_not_finishing_oauth() {
        assert!(!by_id("grok").quirks.completes_oauth);
        assert!(by_id("claude").quirks.completes_oauth);
    }
}
