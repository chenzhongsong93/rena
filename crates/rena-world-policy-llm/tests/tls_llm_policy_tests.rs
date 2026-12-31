use rcgen::generate_simple_self_signed;
use rena_world_policy_llm::{
    canonical_action_signature, sha256_hex, EncodedWireRequest, ParsedHttpsEndpoint,
    SafeHttpConfig, SafeTlsLlmPolicy,
};
use rena_world_spi::{
    ActionArgValue, ActionConsequencePreview, ActorView, DecisionPolicy, GroundedAction, PrefixMap,
    RenaPlugin, SpiError, Truth4,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

struct LoopbackTlsServer {
    address: SocketAddr,
    cert_der: Vec<u8>,
    stop: Arc<AtomicBool>,
    http_requests: Arc<AtomicUsize>,
    captured_bodies: Arc<Mutex<Vec<String>>>,
    thread: Option<JoinHandle<()>>,
}

impl LoopbackTlsServer {
    fn start(status: u16, extra_headers: &str, response_body: Vec<u8>) -> Self {
        let rcgen::CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let cert_der = cert.der().to_vec();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));
        let tls = Arc::new(
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![CertificateDer::from(cert_der.clone())], key)
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let http_requests = Arc::new(AtomicUsize::new(0));
        let captured_bodies = Arc::new(Mutex::new(Vec::new()));

        let t_stop = stop.clone();
        let t_reqs = http_requests.clone();
        let t_bodies = captured_bodies.clone();
        let headers = extra_headers.to_string();

        let thread = thread::spawn(move || {
            while !t_stop.load(Ordering::Acquire) {
                let (socket, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = socket.set_nonblocking(false);
                let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));
                let Ok(conn) = ServerConnection::new(tls.clone()) else {
                    continue;
                };
                let mut stream = StreamOwned::new(conn, socket);
                let mut hdr_buf = Vec::new();
                let mut one = [0u8; 1];
                while hdr_buf.len() < 16 * 1024 && !hdr_buf.ends_with(b"\r\n\r\n") {
                    if stream.read_exact(&mut one).is_err() {
                        break;
                    }
                    hdr_buf.push(one[0]);
                }
                if !hdr_buf.ends_with(b"\r\n\r\n") {
                    continue;
                }
                let hdr_text = String::from_utf8_lossy(&hdr_buf);
                let content_len = hdr_text
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("Content-Length: ")
                            .or_else(|| l.strip_prefix("content-length: "))
                    })
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let mut req_body = vec![0u8; content_len];
                if content_len > 0 && stream.read_exact(&mut req_body).is_err() {
                    continue;
                }
                t_reqs.fetch_add(1, Ordering::AcqRel);
                t_bodies
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&req_body).into_owned());

                let resp_hdr = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
                    response_body.len()
                );
                let _ = stream.write_all(resp_hdr.as_bytes());
                let _ = stream.write_all(&response_body);
                let _ = stream.flush();
                stream.conn.send_close_notify();
                let _ = stream.flush();
            }
        });

        Self {
            address,
            cert_der,
            stop,
            http_requests,
            captured_bodies,
            thread: Some(thread),
        }
    }

    fn base_config(&self, enabled: bool) -> SafeHttpConfig {
        SafeHttpConfig {
            enabled,
            endpoint_url: format!("https://{}/v1/chat/completions", self.address),
            model: "deepseek-reasoner-test".into(),
            api_key: "sk-loopback-secret-9999".into(),
            timeout_ms: 3000,
            max_response_bytes: 8192,
            expected_leaf_sha256_hex: Some(sha256_hex(&self.cert_der)),
            trusted_root_certs_der: vec![self.cert_der.clone()],
            ..SafeHttpConfig::default()
        }
    }
}

impl Drop for LoopbackTlsServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn sample_actor_view() -> ActorView {
    let mut claims = BTreeMap::new();
    claims.insert("ar:ClaimAudit".into(), Truth4::True);
    ActorView {
        world_id: "w-m2".into(),
        branch_id: "main".into(),
        actor: "ar:Archivist".into(),
        current_time_bits: 0f64.to_bits(),
        prefixes: PrefixMap::default(),
        visible_facts: vec![],
        assertions: vec![],
        claim_truths: claims,
    }
}

fn v05_candidate_offer() -> (Vec<GroundedAction>, Vec<ActionConsequencePreview>) {
    let a0 = GroundedAction {
        schema_id: "archive_wait".into(),
        args: BTreeMap::from([(
            "actor".into(),
            ActionArgValue::Symbol("ar:Archivist".into()),
        )]),
    };
    let a1 = GroundedAction {
        schema_id: "archive_pick_seal".into(),
        args: BTreeMap::from([
            (
                "actor".into(),
                ActionArgValue::Symbol("ar:Archivist".into()),
            ),
            ("seal".into(), ActionArgValue::Symbol("ar:SealA".into())),
        ]),
    };
    let a2 = GroundedAction {
        schema_id: "archive_deliver".into(),
        args: BTreeMap::from([
            (
                "actor".into(),
                ActionArgValue::Symbol("ar:Archivist".into()),
            ),
            ("doc".into(), ActionArgValue::Symbol("ar:Dossier1".into())),
        ]),
    };
    let previews = vec![
        ActionConsequencePreview {
            action_index: 0,
            predicted_deltas: BTreeMap::new(),
            triggered_events: vec![],
        },
        ActionConsequencePreview {
            action_index: 1,
            predicted_deltas: BTreeMap::from([("ar:Archivist.load".into(), 1.0)]),
            triggered_events: vec![],
        },
        ActionConsequencePreview {
            action_index: 2,
            predicted_deltas: BTreeMap::from([("ar:Vault.progress".into(), 10.0)]),
            triggered_events: vec!["ar:Delivered".into()],
        },
    ];
    (vec![a0, a1, a2], previews)
}

#[test]
fn canonical_signature_matches_in_memory_policy_byte_for_byte() {
    let (grounded, _) = v05_candidate_offer();
    for action in &grounded {
        let llm_sig = canonical_action_signature(action).unwrap();
        let mem_sig = rena_world_policy::canonical_action_signature(action).unwrap();
        assert_eq!(llm_sig, mem_sig);
    }
}

#[test]
fn safe_tls_llm_policy_enforces_all_guardrails_against_local_tls13_server() {
    let view = sample_actor_view();
    let (grounded, previews) = v05_candidate_offer();
    let target_sig = canonical_action_signature(&grounded[2]).unwrap();

    // Manifest compliance check (migrated from rena-world-api plugin_compliance_tests)
    let manifest = SafeTlsLlmPolicy::new(SafeHttpConfig::default()).manifest();
    assert_eq!(manifest.id, "rena.policy.tls-llm");

    // Guardrail 1: disabled by default -> zero network calls, redaction in Debug
    let ok_json = serde_json::json!({
        "choices": [{
            "finish_reason": "stop",
            "message": {
                "content": serde_json::to_string(&serde_json::json!({
                    "chosen_signature": target_sig,
                    "rationale": "unlocks archive delivery with Truth4 claim"
                })).unwrap()
            }
        }],
        "usage": { "prompt_tokens": 42, "completion_tokens": 11 }
    });
    let server_ok = LoopbackTlsServer::start(200, "", serde_json::to_vec(&ok_json).unwrap());
    let disabled_cfg = server_ok.base_config(false);
    assert!(!format!("{disabled_cfg:?}").contains("sk-loopback-secret-9999"));
    let disabled_policy = SafeTlsLlmPolicy::new(disabled_cfg);
    let err = disabled_policy
        .select(&view, &grounded, &previews)
        .unwrap_err();
    assert!(matches!(err, SpiError::PolicyError(_)));
    assert_eq!(server_ok.http_requests.load(Ordering::Acquire), 0);

    // Guardrail 2: 200 OK succeeds, obeys permutation, keeps cost_usd=None when pricing unknown.
    let enabled_policy = SafeTlsLlmPolicy::new(server_ok.base_config(true));
    let decision = enabled_policy.select(&view, &grounded, &previews).unwrap();
    assert_eq!(decision.chosen_index, 2);

    let reordered = vec![
        grounded[2].clone(),
        grounded[0].clone(),
        grounded[1].clone(),
    ];
    let index_map = [2usize, 0, 1];
    let reordered_previews: Vec<ActionConsequencePreview> = index_map
        .iter()
        .enumerate()
        .filter_map(|(new_idx, &orig_idx)| {
            previews
                .iter()
                .find(|p| p.action_index == orig_idx)
                .map(|p| ActionConsequencePreview {
                    action_index: new_idx,
                    predicted_deltas: p.predicted_deltas.clone(),
                    triggered_events: p.triggered_events.clone(),
                })
        })
        .collect();
    let reordered_dec = enabled_policy
        .select(&view, &reordered, &reordered_previews)
        .unwrap();
    assert_eq!(reordered_dec.chosen_index, 0);

    let bodies = server_ok.captured_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0], bodies[1]);
    drop(bodies);

    let evidence = enabled_policy.last_evidence().unwrap();
    assert_eq!(evidence.status_code, 200);
    assert_eq!(evidence.cost_usd, None);
    assert_eq!(evidence.chosen_signature, target_sig);

    // Guardrail 3: 302 redirect rejected
    let server_302 = LoopbackTlsServer::start(
        302,
        "Location: https://evil.example/exfiltrate\r\n",
        b"{}".to_vec(),
    );
    let err_302 = SafeTlsLlmPolicy::new(server_302.base_config(true))
        .select(&view, &grounded, &previews)
        .unwrap_err();
    assert!(err_302.to_string().contains("redirect"));

    // Guardrail 4: finish_reason == "length" rejected
    let trunc_json = serde_json::json!({
        "choices": [{
            "finish_reason": "length",
            "message": { "content": format!("{{\"chosen_signature\":\"{target_sig}\"}}") }
        }]
    });
    let server_trunc = LoopbackTlsServer::start(200, "", serde_json::to_vec(&trunc_json).unwrap());
    let err_trunc = SafeTlsLlmPolicy::new(server_trunc.base_config(true))
        .select(&view, &grounded, &previews)
        .unwrap_err();
    assert!(err_trunc.to_string().contains("finish_reason=length"));

    // Guardrail 5: oversized response rejected
    let server_big = LoopbackTlsServer::start(200, "", vec![b' '; 2048]);
    let mut cfg_small = server_big.base_config(true);
    cfg_small.max_response_bytes = 256;
    let err_big = SafeTlsLlmPolicy::new(cfg_small)
        .select(&view, &grounded, &previews)
        .unwrap_err();
    assert!(err_big.to_string().contains("max_response_bytes"));

    // Guardrail 6: leaf SHA-256 pin mismatch aborts before sending bearer header
    let server_pin = LoopbackTlsServer::start(200, "", serde_json::to_vec(&ok_json).unwrap());
    let mut bad_pin_cfg = server_pin.base_config(true);
    bad_pin_cfg.expected_leaf_sha256_hex = Some("0".repeat(64));
    let err_pin = SafeTlsLlmPolicy::new(bad_pin_cfg)
        .select(&view, &grounded, &previews)
        .unwrap_err();
    assert!(matches!(err_pin, SpiError::PolicyError(_)));
    assert_eq!(server_pin.http_requests.load(Ordering::Acquire), 0);

    // Guardrail 7: hallucinated action signature rejected
    let hall_json = serde_json::json!({
        "choices": [{
            "finish_reason": "stop",
            "message": { "content": "{\"chosen_signature\":\"deadbeef\"}" }
        }]
    });
    let server_hall = LoopbackTlsServer::start(200, "", serde_json::to_vec(&hall_json).unwrap());
    let err_hall = SafeTlsLlmPolicy::new(server_hall.base_config(true))
        .select(&view, &grounded, &previews)
        .unwrap_err();
    assert!(err_hall.to_string().contains("outside grounded whitelist"));

    // Wire zeroize check
    let ep = ParsedHttpsEndpoint::parse(&server_ok.base_config(true).endpoint_url).unwrap();
    let mut wire = EncodedWireRequest::build(&ep, "sk-drop-check", b"{}").unwrap();
    assert!(!format!("{wire:?}").contains("sk-drop-check"));
    wire.zeroize_in_place();
    assert!(wire.as_bytes().iter().all(|&b| b == 0));
}
