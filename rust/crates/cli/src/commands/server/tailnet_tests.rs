use serde_json::json;

use super::*;

fn running() -> Value {
    json!({
        "BackendState": "Running",
        "Self": {"DNSName": "studio.example.ts.net."},
        "CertDomains": ["studio.example.ts.net"],
    })
}

#[test]
fn the_host_needs_a_connected_node_with_https() {
    assert_eq!(https_host(&running()).unwrap(), "studio.example.ts.net");
    let mut stopped = running();
    stopped["BackendState"] = json!("NeedsLogin");
    let error = https_host(&stopped).unwrap_err().to_string();
    assert!(error.contains("NeedsLogin"), "{error}");
    let mut no_https = running();
    no_https["CertDomains"] = Value::Null;
    assert!(https_host(&no_https).is_err());
}

#[test]
fn shares_and_funnels_are_found_in_every_session() {
    let background = json!({"TCP": {"8443": {"HTTPS": true}},
        "AllowFunnel": {"studio.example.ts.net:8443": true}});
    assert!(is_shared(&background, 8443));
    assert!(is_funneled(&background, 8443));
    assert!(!is_shared(&background, 443), "8443 is not 443");
    assert!(!is_funneled(&background, 443));
    let foreground = json!({"Foreground": {"session": {"TCP": {"4570": {"HTTPS": true}}}}});
    assert!(is_shared(&foreground, 4570));
    assert!(!is_funneled(&foreground, 4570));
    let off = json!({"AllowFunnel": {"studio.example.ts.net:4570": false}});
    assert!(!is_funneled(&off, 4570));
    assert!(!is_shared(&json!({}), 4570));
}

#[test]
fn a_shared_gate_listens_on_loopback_only() {
    assert_eq!(tailnet_bind("0.0.0.0:1402").unwrap(), "127.0.0.1:1402");
    assert_eq!(tailnet_bind("[::]:1402").unwrap(), "127.0.0.1:1402");
    assert_eq!(tailnet_bind("127.0.0.1:4570").unwrap(), "127.0.0.1:4570");
    assert!(tailnet_bind("192.168.1.10:4570").is_err(), "a LAN address");
    assert!(tailnet_bind("127.0.0.1:0").is_err(), "no fixed port");
}

#[test]
fn only_a_loopback_rpc_is_shared() {
    let shared = Some("127.0.0.1:8899".to_string());
    assert_eq!(loopback_http_bind("http://127.0.0.1:8899"), shared);
    assert_eq!(loopback_http_bind("http://localhost:8899/"), shared);
    assert_eq!(loopback_http_bind("https://402.surfnet.dev:8899"), None);
    assert_eq!(loopback_http_bind("http://10.0.0.4:8899"), None);
}

/// A stand-in `tailscale`: `serve` records its arguments and pid, "shares"
/// the port, and runs until it is stopped.
#[cfg(unix)]
mod with_a_fake_cli {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn fake(dir: &Path, serve: &str) -> PathBuf {
        std::fs::write(dir.join("status.json"), running().to_string()).unwrap();
        std::fs::write(dir.join("serve.json"), "{}").unwrap();
        let cli = dir.join("tailscale");
        let script = format!(
            "#!/bin/sh\ncd '{}'\ncase \"$1 $2\" in\n\"status --json\") cat status.json;;\n\
             \"serve status\") cat serve.json;;\n*) {serve};;\nesac\n",
            dir.display()
        );
        std::fs::write(&cli, script).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        cli
    }

    // `mv` because the share is polled meanwhile: a plain write can be read
    // half done.
    const SHARES_4570: &str = r#"echo "$@" > args; echo $$ > pid
        echo '{"Foreground":{"s":{"TCP":{"4570":{"HTTPS":true}}}}}' > next.json
        mv next.json serve.json
        exec sleep 60"#;

    fn is_alive(pid: &str) -> bool {
        Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    fn dies(pid: &str) -> bool {
        (0..50).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            !is_alive(pid)
        })
    }

    #[test]
    fn a_share_serves_https_and_ends_with_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let mut tailnet = Tailnet::connect_with(fake(dir.path(), SHARES_4570)).unwrap();
        let url = tailnet.share("127.0.0.1:4570").unwrap();
        assert_eq!(url, "https://studio.example.ts.net:4570");
        let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
        assert_eq!(args.trim(), "serve --https=4570 http://127.0.0.1:4570");
        let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
        assert!(is_alive(&pid));

        // Taken now: a second gate must not replace it.
        let error = tailnet.share("127.0.0.1:4570").unwrap_err().to_string();
        assert!(error.contains("already shared"), "{error}");

        drop(tailnet);
        assert!(dies(&pid), "the share outlived pay");
    }

    #[test]
    fn a_share_ends_even_when_pay_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let cli = fake(dir.path(), SHARES_4570);
        let mut child = spawn_serve(&cli, 4570).unwrap();
        let pid_file = dir.path().join("pid");
        let pid = (0..50)
            .find_map(|_| {
                std::thread::sleep(Duration::from_millis(100));
                std::fs::read_to_string(&pid_file)
                    .ok()
                    .filter(|pid| pid.ends_with('\n'))
            })
            .expect("serve starts");
        assert!(is_alive(&pid));
        // What the kernel does to pay's descriptors when it dies.
        drop(child.stdin.take());
        assert!(dies(&pid), "the share outlived pay");
        child.wait().unwrap();
    }

    #[test]
    fn a_public_port_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut tailnet = Tailnet::connect_with(fake(dir.path(), SHARES_4570)).unwrap();
        let funnel = json!({"AllowFunnel": {"studio.example.ts.net:4570": true}});
        std::fs::write(dir.path().join("serve.json"), funnel.to_string()).unwrap();
        let error = tailnet.share("127.0.0.1:4570").unwrap_err().to_string();
        assert!(error.contains("public internet"), "{error}");
        assert!(!dir.path().join("args").exists(), "never ran serve");
    }

    #[test]
    fn a_refused_share_quotes_tailscale() {
        let dir = tempfile::tempdir().unwrap();
        let cli = fake(
            dir.path(),
            "echo 'Serve is not enabled on your tailnet.'; exit 1",
        );
        let mut tailnet = Tailnet::connect_with(cli).unwrap();
        let error = tailnet.share("127.0.0.1:4570").unwrap_err().to_string();
        assert!(error.contains("Serve is not enabled"), "{error}");
    }
}
