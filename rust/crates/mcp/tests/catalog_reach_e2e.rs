//! A caller limited to Pay's catalog (Claude, on mcp.pay.sh) through real MCP
//! initialization, `tools/list` and `tools/call`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pay_core::accounts::MemoryAccountsStore;
use pay_mcp::{ApprovalPolicy, CallScope, CurlReach, PayContext, PayMcp};
use rmcp::{
    ServiceExt,
    model::CallToolRequestParams,
    service::{Peer, RequestContext, RoleServer},
};
use serde_json::json;

struct NoPayment;

impl ApprovalPolicy for NoPayment {
    fn gate(&self, _: Option<&Peer<RoleServer>>) -> pay_core::signer::AuthOverride {
        panic!("a refused URL must not reach payment");
    }
}

/// A hosted caller whose `curl` has `reach`.
struct HostedCaller {
    reach: CurlReach,
}

impl PayContext for HostedCaller {
    fn scope(&self, _: &RequestContext<RoleServer>) -> Result<CallScope, rmcp::ErrorData> {
        Ok(CallScope {
            accounts: Arc::new(MemoryAccountsStore::new()),
            network_override: None,
            account_override: None,
            rpc_url_override: None,
            approval: Arc::new(NoPayment),
            payment_permissions: None,
            local_files: None,
            outbound_policy: pay_core::client::fetch::OutboundPolicy::PublicInternetOnly,
            curl_reach: self.reach,
        })
    }

    fn curl_reach(&self, _: &RequestContext<RoleServer>) -> CurlReach {
        self.reach
    }
}

async fn connect(
    reach: CurlReach,
) -> (
    rmcp::service::RunningService<RoleServer, PayMcp>,
    rmcp::service::RunningService<rmcp::RoleClient, ()>,
) {
    let (server_transport, client_transport) = tokio::io::duplex(65536);
    let (server, client) = tokio::join!(
        PayMcp::with_hosted_context(Arc::new(HostedCaller { reach }), Arc::default())
            .serve(server_transport),
        ().serve(client_transport),
    );
    (server.unwrap(), client.unwrap())
}

async fn listed_curl(reach: CurlReach) -> (rmcp::model::Tool, Vec<rmcp::model::Tool>) {
    let (server, client) = connect(reach).await;
    let tools = client.list_all_tools().await.unwrap();
    client.cancel().await.unwrap();
    server.cancel().await.unwrap();
    let curl = tools
        .iter()
        .find(|tool| tool.name == "curl")
        .cloned()
        .expect("curl is listed");
    (curl, tools)
}

#[tokio::test]
async fn a_catalog_only_caller_is_listed_a_catalog_only_curl() {
    let (scoped, scoped_tools) = listed_curl(CurlReach::PayCatalogOnly).await;
    let (open, open_tools) = listed_curl(CurlReach::AnyUrl).await;

    assert_eq!(scoped.title.as_deref(), Some("Call a Pay catalog API"));
    let description = scoped.description.as_deref().unwrap_or_default();
    assert!(description.contains("only calls APIs listed in Pay's catalog"));
    assert!(description.contains("cannot fetch arbitrary web addresses"));
    assert!(description.contains("402"));

    assert_eq!(open.title.as_deref(), Some("Call an API through Pay"));
    let description = open.description.as_deref().unwrap_or_default();
    assert!(description.contains("for any URL that returns HTTP 402"));
    // Hosted: neither caller is offered a file body the server refuses.
    for curl in [&scoped, &open] {
        let properties = curl.input_schema["properties"].as_object().unwrap();
        assert!(properties.contains_key("url"));
        assert!(!properties.contains_key("body_file"));
    }

    // Only curl's words differ: the same tools, schemas and hints.
    assert_eq!(scoped.input_schema, open.input_schema);
    let names = |tools: &[rmcp::model::Tool]| -> Vec<String> {
        tools.iter().map(|tool| tool.name.to_string()).collect()
    };
    assert_eq!(names(&scoped_tools), names(&open_tools));
    for (left, right) in scoped_tools.iter().zip(&open_tools) {
        if left.name != "curl" {
            assert_eq!(left, right, "{}", left.name);
        }
    }
}

#[tokio::test]
async fn a_catalog_only_caller_cannot_curl_an_address_outside_it() {
    // A live listener on loopback that counts every connection it accepts.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    let listening = tokio::spawn(async move {
        while listener.accept().await.is_ok() {
            counter.fetch_add(1, Ordering::SeqCst);
        }
    });

    let (server, client) = connect(CurlReach::PayCatalogOnly).await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("curl").with_arguments(
                json!({ "url": format!("http://127.0.0.1:{port}/anything") })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .expect("a refusal is a tool result");
    client.cancel().await.unwrap();
    server.cancel().await.unwrap();
    listening.abort();

    assert_eq!(result.is_error, Some(true));
    let text = result
        .content
        .first()
        .and_then(|content| content.as_text())
        .map(|text| text.text.clone())
        .unwrap_or_default();
    // Refused by the catalog reach itself, before the public-only transport.
    assert!(text.contains("not an API in Pay's catalog"), "{text}");
    assert!(text.contains("search_catalog"), "{text}");
    assert!(
        text.contains("Nothing was sent and nothing was paid"),
        "{text}"
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 0, "no request was made");
}
