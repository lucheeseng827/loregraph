//! The System-1 client against a **real HTTP server**, over a real socket.
//!
//! The unit tests in `src/systemone.rs` cover the protocol as pure functions; this covers the
//! part they cannot — that the client actually speaks HTTP to a server on `POST /v1/systemone`,
//! keyless, and understands the response shapes the self-hostable servers in this family
//! actually return rather than only the reference ones.
//!
//! The stub is a bare `TcpListener` writing a fixed response: no HTTP-server dependency is added
//! to a crate whose whole posture is a lean default build.
#![cfg(feature = "systemone")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;

use lore::systemone::{
    Answer, Ask, ProviderKind, Question, SystemOne, SystemOneClient, SystemOneConfig,
};

/// What the stub saw, so a test can assert on the request as well as the reply.
struct Seen {
    body: serde_json::Value,
    had_auth: bool,
}

/// Serve exactly one request on an ephemeral port, reply with `reply`, and report what arrived.
///
/// Returns the bound address and a receiver for the observed request.
fn serve_once(reply: serde_json::Value) -> (String, mpsc::Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let addr = listener.local_addr().unwrap().to_string();
    let (tx, rx) = mpsc::channel();

    std::thread::spawn(move || {
        let Ok((stream, _)) = listener.accept() else { return };
        let _ = handle(stream, &reply, &tx);
    });

    (addr, rx)
}

fn handle(
    mut stream: TcpStream,
    reply: &serde_json::Value,
    tx: &mpsc::Sender<Seen>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);

    // Request line + headers.
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let request_line = line.trim_end().to_string();

    let mut len = 0usize;
    let mut had_auth = false;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h.trim().is_empty() {
            break;
        }
        let lower = h.to_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
        if lower.starts_with("authorization:") {
            had_auth = true;
        }
    }

    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let body: serde_json::Value = serde_json::from_slice(&buf).unwrap_or(serde_json::Value::Null);

    // The path is part of the contract: a bare base URL must have been normalized to this.
    assert!(
        request_line.starts_with("POST /v1/systemone "),
        "client must POST the protocol path, got {request_line:?}"
    );
    let _ = tx.send(Seen { body, had_auth });

    let payload = serde_json::to_vec(reply).unwrap();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    )?;
    stream.write_all(&payload)?;
    stream.flush()
}

fn client_for(addr: &str, api_key: Option<&str>) -> SystemOneClient {
    SystemOneClient::new(SystemOneConfig {
        provider: ProviderKind::Von,
        // Deliberately a BARE base URL: the client must append the protocol path itself, which
        // the stub asserts on. This is the ergonomic the ecosystem needs — people export
        // `http://localhost:8000`, not the full path.
        endpoint: lore::systemone::normalize_endpoint(&format!("http://{addr}")),
        api_key: api_key.map(str::to_string),
        model: "von-1.0.0".to_string(),
        timeout: std::time::Duration::from_secs(5),
    })
}

fn intent_ask() -> Ask {
    Ask::new("what happened yesterday").ask(
        "intent",
        Question::Choice {
            instructions: "which?".into(),
            options: vec![
                ("decision".into(), None),
                ("timeline".into(), None),
                ("code_lookup".into(), None),
            ],
        },
    )
}

#[test]
fn a_keyless_server_is_called_without_an_authorization_header() {
    // The bug this pins: while the key was the on-switch, a keyless self-hosted server could not
    // be configured at all — and sending it a bearer token it cannot validate is its own failure.
    let (addr, rx) = serve_once(serde_json::json!({
        "model": "von-1.0.0",
        "answers": { "intent": {
            "type": "choice", "choice": "timeline",
            "probabilities": { "timeline": 0.9, "decision": 0.05, "code_lookup": 0.05 },
            "confidence": 0.9 } },
        "usage": { "input_tokens": 12, "output_tokens": 0 }
    }));

    let verdict = client_for(&addr, None).ask(&intent_ask()).expect("the call succeeds");
    assert_eq!(verdict.model, "von-1.0.0");
    assert_eq!(verdict.usage.input_tokens, 12);
    assert_eq!(verdict.get("intent").unwrap().as_choice().unwrap(), ("timeline", 0.9));

    let seen = rx.recv().expect("the stub saw a request");
    assert!(!seen.had_auth, "no key configured -> no Authorization header");
    assert_eq!(seen.body["model"], "von-1.0.0");
    assert_eq!(seen.body["state"], "what happened yesterday");
    assert_eq!(seen.body["questions"]["intent"]["type"], "choice");
}

#[test]
fn a_configured_key_is_sent_as_a_bearer_token() {
    let (addr, rx) = serve_once(serde_json::json!({
        "model": "jev-1.13.0",
        "answers": { "intent": { "type": "choice", "choice": "decision",
                                 "probabilities": { "decision": 0.7 }, "confidence": 0.7 } }
    }));
    client_for(&addr, Some("a-token")).ask(&intent_ask()).unwrap();
    assert!(rx.recv().unwrap().had_auth, "a configured key must be sent");
}

#[test]
fn the_divergent_response_shapes_are_understood_over_the_wire() {
    // Exactly what a self-hosted server in this family returns and the reference protocol does
    // not: a POSITIONAL choice probability array, a `confidence` on a noul, and score
    // probabilities as an index-keyed object.
    let (addr, _rx) = serve_once(serde_json::json!({
        "model": "von-1.0.0",
        "answers": {
            "intent":  { "type": "choice", "choice": "timeline",
                         "probabilities": [0.07, 0.86, 0.07], "confidence": 0.86 },
            "is_dec":  { "type": "noul", "noul": 0.95, "confidence": 0.40 },
            "quality": { "type": "score", "score": 1.4, "legend": ["a", "b", "c"],
                         "probabilities": { "0": 0.1, "1": 0.5, "2": 0.4 }, "confidence": 0.7 }
        }
    }));

    let ask = intent_ask()
        .ask("is_dec", Question::Noul { instructions: "decision?".into(), criteria: None })
        .ask(
            "quality",
            Question::Score { instructions: "how good?".into(), levels: vec!["a".into(), "b".into(), "c".into()] },
        );
    let v = client_for(&addr, None).ask(&ask).unwrap();

    // The array was labelled by the option order we declared — `timeline` is index 1.
    let (choice, p) = v.get("intent").unwrap().as_choice().unwrap();
    assert_eq!(choice, "timeline");
    assert!((p - 0.86).abs() < 1e-6, "positional probabilities must be labelled, got {p}");

    // The server's own noul confidence wins over our derived |p-0.5|*2 = 0.9 …
    assert!((v.get("is_dec").unwrap().confidence() - 0.40).abs() < 1e-6);
    // … which means the gate follows the server: 0.40 < 0.6, so this judgment is not used.
    assert!(v.get_confident("is_dec", 0.6).is_none());

    match v.get("quality").unwrap() {
        Answer::Score { probabilities, score, .. } => {
            assert!((score - 1.4).abs() < 1e-6);
            assert_eq!(probabilities, &vec![0.1, 0.5, 0.4], "index-keyed object, numerically ordered");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn structured_state_reaches_the_server_as_json() {
    let (addr, rx) = serve_once(serde_json::json!({
        "model": "von-1.0.0",
        "answers": { "act": { "type": "noul", "noul": 0.9 } }
    }));
    let ask = Ask::with_state(serde_json::json!({ "error": "disk at 98%", "host": "db-1" }))
        .ask("act", Question::Noul { instructions: "intervene?".into(), criteria: None });

    let v = client_for(&addr, None).ask(&ask).unwrap();
    assert!((v.get("act").unwrap().as_noul().unwrap() - 0.9).abs() < 1e-6);

    let seen = rx.recv().unwrap();
    assert_eq!(seen.body["state"]["error"], "disk at 98%", "an object state is sent verbatim");
    assert_eq!(seen.body["state"]["host"], "db-1");
}

#[test]
fn probe_reports_the_model_the_server_answered_as() {
    let (addr, _rx) = serve_once(serde_json::json!({
        "model": "openjev-0.3.1",
        "answers": { "reachable": { "type": "noul", "noul": 0.99 } }
    }));
    assert_eq!(client_for(&addr, None).probe().unwrap(), "openjev-0.3.1");
}

#[test]
fn a_server_that_answers_nothing_is_a_probe_failure_not_a_silent_pass() {
    // A server on the right path that does not implement `noul` must not read as healthy.
    let (addr, _rx) = serve_once(serde_json::json!({ "model": "mystery", "answers": {} }));
    let err = client_for(&addr, None).probe().unwrap_err().to_string();
    assert!(err.contains("noul"), "the failure should name what is missing: {err}");
}

#[test]
fn a_dead_endpoint_errors_rather_than_hanging() {
    // Nothing is listening: the caller must get an error it can fall back from, fast.
    let cfg = SystemOneConfig {
        provider: ProviderKind::Custom("dead".into()),
        endpoint: "http://127.0.0.1:1/v1/systemone".to_string(),
        api_key: None,
        model: "x".to_string(),
        timeout: std::time::Duration::from_millis(500),
    };
    assert!(SystemOneClient::new(cfg).ask(&intent_ask()).is_err());
}
