//! Runs the gateway in front of fake backends and checks how stored keys and
//! https backends are handled.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const LIST: &str =
    r#"{"data":[{"id":"other","context_length":1},{"id":"org/model","context_length":4096}]}"#;

/// Reads one message: headers plus a Content-Length body.
fn message(stream: &mut TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    while let Ok(n @ 1..) = stream.read(&mut chunk) {
        bytes.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&bytes);
        // A TLS ClientHello starts with byte 22 and never forms an HTTP head.
        if bytes[0] == 22 {
            break;
        }
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text[..end]
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length: ")
                        .map(|n| n.parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if bytes.len() >= end + 4 + length {
                break;
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A backend that lists two models, answers anything else with "ok", and
/// records every request it gets.
fn backend() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let request = message(&mut stream);
            let reply = if request.starts_with("GET /v1/models ") {
                LIST
            } else {
                "ok"
            };
            log.lock().unwrap().push(request);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    (address, seen)
}

struct Gateway {
    child: Child,
    address: SocketAddr,
    dir: PathBuf,
}

impl Gateway {
    /// Starts the gateway; KEY in the config stands for the key file's path.
    fn start(test: &str, backends: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("gateway-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("key");
        std::fs::write(&key, "sk-stored\n").unwrap();
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let config = dir.join("config.toml");
        let backends = backends.replace("KEY", key.to_str().unwrap());
        std::fs::write(&config, format!("listen = \"{address}\"\n{backends}")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_gateway"))
            .arg(&config)
            .spawn()
            .unwrap();
        let gateway = Gateway {
            child,
            address,
            dir,
        };
        for _ in 0..100 {
            if TcpStream::connect(address).is_ok() {
                return gateway;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("gateway did not start");
    }

    fn send(&self, line: &str, headers: &str, body: &str) -> String {
        let mut stream = TcpStream::connect(self.address).unwrap();
        write!(
            stream,
            "{line} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}\r\n{body}",
            body.len()
        )
        .unwrap();
        message(&mut stream)
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const CLIENT_KEYS: &str = "Authorization: Bearer from-client\r\nX-Api-Key: from-client\r\n";
const CHAT: &str = "POST /v1/chat/completions";

#[test]
fn stored_key_goes_only_to_its_backend() {
    let (local, local_seen) = backend();
    let (remote, remote_seen) = backend();
    let gateway = Gateway::start(
        "keys",
        &format!(
            "[[backend]]\nname = \"local\"\nurl = \"http://{local}\"\n\
             [[backend]]\nname = \"remote\"\nurl = \"http://{remote}\"\napi_key_file = 'KEY'\n"
        ),
    );
    for model in ["local", "remote"] {
        let reply = gateway.send(CHAT, CLIENT_KEYS, &format!(r#"{{"model":"{model}"}}"#));
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    }
    let remote = remote_seen.lock().unwrap().join("\n");
    assert!(
        remote.contains("Authorization: Bearer sk-stored\r\n"),
        "{remote}"
    );
    assert!(!remote.contains("from-client"), "{remote}");
    let local = local_seen.lock().unwrap().join("\n");
    assert!(
        local.contains("Authorization: Bearer from-client\r\n"),
        "{local}"
    );
    assert!(!local.contains("sk-stored"), "{local}");
}

#[test]
fn web_pages_cannot_use_a_stored_key() {
    let (address, seen) = backend();
    let gateway = Gateway::start(
        "origin",
        &format!(
            "[[backend]]\nname = \"open\"\nurl = \"http://{address}\"\n\
             [[backend]]\nname = \"keyed\"\nurl = \"http://{address}\"\napi_key_file = 'KEY'\n"
        ),
    );
    let origin = "Origin: https://evil.example\r\n";
    let reply = gateway.send(CHAT, origin, r#"{"model":"keyed"}"#);
    assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");
    assert!(seen.lock().unwrap().is_empty());
    let reply = gateway.send(CHAT, origin, r#"{"model":"open"}"#);
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
}

#[test]
fn https_backend_never_gets_plaintext() {
    let (address, seen) = backend(); // speaks plain HTTP, so the handshake fails
    let gateway = Gateway::start(
        "plaintext",
        &format!("[[backend]]\nname = \"m\"\nurl = \"https://{address}\"\napi_key_file = 'KEY'\n"),
    );
    let reply = gateway.send(CHAT, "", r#"{"model":"m"}"#);
    assert!(reply.starts_with("HTTP/1.1 502"), "{reply}");
    let seen = seen.lock().unwrap().join("\n");
    assert!(!seen.is_empty() && !seen.contains("sk-stored") && !seen.contains("POST"));
}

#[test]
fn inventory_uses_the_matching_model() {
    let (address, seen) = backend();
    let gateway = Gateway::start(
        "inventory",
        &format!(
            "[[backend]]\nname = \"a\"\nurl = \"http://{address}\"\nupstream_model = \"org/model\"\napi_key_file = 'KEY'\n\
             [[backend]]\nname = \"b\"\nurl = \"http://{address}\"\naliases = [\"org/model-b\"]\n"
        ),
    );
    let reply = gateway.send("GET /v1/models", CLIENT_KEYS, "");
    let body: serde_json::Value =
        serde_json::from_str(reply.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body["data"][0]["id"], "a");
    assert_eq!(body["data"][0]["context_length"], 4096);
    assert_eq!(body["data"][1]["id"], "b");
    assert!(body["data"][1].get("context_length").is_none(), "{body}");
    let seen = seen.lock().unwrap().join("\n");
    assert_eq!(seen.matches("sk-stored").count(), 1);
    assert!(!seen.contains("from-client"), "{seen}");
}
