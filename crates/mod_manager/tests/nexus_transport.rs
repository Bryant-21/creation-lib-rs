//! HttpTransport against a local socket server: redirect policy and status passthrough.
//! No test reaches nexusmods.com.

use mod_manager::error::Error;
use mod_manager::nexus_transport::{HttpTransport, NexusRequest, NexusTransport};
use std::io::{Read, Write};
use std::net::TcpListener;

/// Answers each accepted connection with the next canned response, then stops.
fn serve(responses: Vec<String>) -> (u16, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let worker = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for response in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap() == 0 {
                    break;
                }
                request.push(byte[0]);
            }
            seen.push(String::from_utf8_lossy(&request).into_owned());
            stream.write_all(response.as_bytes()).unwrap();
        }
        seen
    });
    (port, worker)
}

fn get(port: u16, path: &str, api: bool) -> NexusRequest {
    NexusRequest {
        url: format!("http://127.0.0.1:{port}{path}"),
        method: "GET".into(),
        headers: vec![("apikey".into(), "fixture-session-key".into())],
        body: None,
        api,
    }
}

fn ok(body: &str) -> String {
    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-Fixture: yes\r\nConnection: close\r\n\r\n{body}", body.len())
}

fn redirect(location: &str) -> String {
    format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

#[test]
fn status_headers_and_body_pass_through() {
    let (port, worker) = serve(vec![ok("{\"a\":1}")]);
    let transport = HttpTransport::new().unwrap();
    let mut response = transport.send(get(port, "/v1/x.json", true)).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.header("X-Fixture"), Some("yes"));
    let mut body = String::new();
    response.body.read_to_string(&mut body).unwrap();
    assert_eq!(body, "{\"a\":1}");
    let seen = worker.join().unwrap();
    assert!(seen[0].to_ascii_lowercase().contains("apikey: fixture-session-key"));
}

#[test]
fn api_requests_never_follow_redirects_so_credentials_stay_put() {
    let (port, worker) = serve(vec![redirect("https://files.nexusmods.com/a")]);
    let error = HttpTransport::new().unwrap().send(get(port, "/v1/x.json", true)).err().unwrap();
    assert!(matches!(&error, Error::Nexus { .. }));
    assert!(error.to_string().contains("credentials were not forwarded"), "{error}");
    worker.join().unwrap();
}

#[test]
fn download_redirects_must_stay_on_approved_cdn_hosts() {
    let (port, worker) = serve(vec![redirect("https://evil.example/a")]);
    let error = HttpTransport::new().unwrap().send(get(port, "/a.zip", false)).err().unwrap();
    assert!(error.to_string().contains("approved HTTPS CDN hosts"), "{error}");
    worker.join().unwrap();
    let (port, worker) = serve(vec![redirect("http://127.0.0.1:1/a")]);
    let error = HttpTransport::new().unwrap().send(get(port, "/a.zip", false)).err().unwrap();
    assert!(error.to_string().contains("approved HTTPS CDN hosts"), "{error}");
    worker.join().unwrap();
}
