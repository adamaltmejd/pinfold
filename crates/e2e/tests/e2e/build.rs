//! Guarantee 44: image work stays in its own VM.

use std::fs;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use e2e::{TestEnv, box_name, run};
use serde_json::json;

const BUILD: Duration = Duration::from_secs(600);

/// A RUN step that records, in /e2e, a direct connection to `direct`,
/// and the response head of a plain HTTP request through the build's
/// proxy to each host. bash's /dev/tcp needs no tool the base lacks, and
/// unlike curl it ignores `NO_PROXY`, so `localhost` goes to the proxy.
fn recipe(direct: SocketAddr) -> String {
    format!(
        r#"FROM debian:trixie-slim
RUN <<EOF
#!/bin/bash
mkdir /e2e
timeout 20 bash -c 'exec 3<>/dev/tcp/{ip}/{port}' 2> /e2e/direct-error
echo "$?" > /e2e/direct
proxy=${{http_proxy#http://}}
for host in example.com localhost; do
  timeout 30 bash -c 'exec 3<>"/dev/tcp/${{1%:*}}/${{1##*:}}" &&
    printf "GET http://%s/ HTTP/1.1\r\nHost: %s\r\nConnection: close\r\n\r\n" "$2" "$2" >&3 &&
    tr -d "\r" <&3 | sed "/^$/q"' sh "$proxy" "$host" > /e2e/$host
done
EOF
"#,
        ip = direct.ip(),
        port = direct.port(),
    )
}

#[test]
fn image_work_stays_in_its_own_vm() {
    // Sabotage (run): in core/proxy.rs's `start_build`, serve
    // `Allow::Listed(Vec::new())` instead of `Allow::Any`. The base image's
    // pull through the proxy is then refused and the build fails.
    // Sabotage (not run): in core/proxy.rs's `resolve_checked`, skip the
    // refused-address check. localhost then reaches the runner's own
    // loopback instead of getting the 403 naming `loopback`.
    // The direct connection from the host and example.com through the
    // proxy are the positive controls.
    let env = TestEnv::own_cache("build");

    // example.com's IPv4 address as the host resolves it, reachable.
    let v4 = ("example.com", 80)
        .to_socket_addrs()
        .expect("resolve example.com")
        .find(SocketAddr::is_ipv4)
        .expect("an IPv4 address for example.com");
    TcpStream::connect_timeout(&v4, Duration::from_secs(20))
        .expect("the host connects to example.com directly");

    let dir = env.root().join("recipe");
    fs::create_dir(&dir).unwrap();
    let containerfile = dir.join("Containerfile");
    fs::write(&containerfile, recipe(v4)).unwrap();
    let name = format!("e2e-{}-build", std::process::id());
    let built = run(
        env.command()
            .args(["image", "build", &name, "--no-cache", "--containerfile"])
            .arg(&containerfile)
            .arg("--context")
            .arg(&dir),
        BUILD,
    );
    assert_eq!(built.code, 0, "image build: {built:?}");

    // Sabotage (not run): in core/image/preparation/vz.rs (macOS) or
    // firecracker.rs (Linux), give the builder VM a NAT network device and
    // have init configure its route. The direct connection then succeeds.
    // The RUN step has no route of its own: bash exits 1, not timeout's
    // 124, with the kernel's ENETUNREACH text. Through the proxy
    // example.com answers, and localhost gets the proxy's 403 whose
    // `Proxy-Status` `details` names its refused class (Egress proxy).
    let boxed = box_name("build");
    let up = env.up(&json!({
        "name": boxed,
        "image": format!("localhost/pinfold/image-{name}:latest"),
    }));
    let read = |file: &str| {
        let out = env.exec(&boxed, &["cat", &format!("/e2e/{file}")]);
        assert_eq!(out.code, 0, "cat {file}: {out:?}");
        out.stdout.trim().to_string()
    };
    assert_eq!(read("direct"), "1", "the direct connection's exit");
    let error = read("direct-error");
    assert!(error.contains("Network is unreachable"), "{error}");
    let example = read("example.com");
    assert_eq!(status(&example), "200", "{example}");
    let local = read("localhost");
    assert_eq!(status(&local), "403", "{local}");
    let details = local
        .lines()
        .find_map(|line| line.strip_prefix("Proxy-Status:"))
        .and_then(|value| value.split("details=").nth(1));
    assert_eq!(details, Some("\"loopback\""), "{local}");
    drop(up);
}

/// The code from a response head's `HTTP/1.1 CODE REASON` line.
fn status(head: &str) -> &str {
    let mut words = head.lines().next().unwrap_or_default().split(' ');
    match (words.next(), words.next()) {
        (Some(version), Some(code)) if version.starts_with("HTTP/") => code,
        _ => panic!("no HTTP status line: {head:?}"),
    }
}
