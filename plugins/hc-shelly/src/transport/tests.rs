use super::*;
use crate::rpc::{shelly_error, ShellyClient, ShellyError};
use bytes::BytesMut;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::{timeout, Duration},
};

fn dimmer(transport: Transport) -> DeviceEntry {
    DeviceEntry {
        expected_mac: None,
        id: "hall".into(),
        name: "Hall".into(),
        host: "127.0.0.1".into(),
        password: String::new(),
        transport,
        mqtt_topic: "hall".into(),
        udp_port: None,
    }
}

fn response(request: &Value, step: usize) -> Value {
    let result = match step {
        0 => {
            assert_eq!(request["method"], "Shelly.GetDeviceInfo");
            json!({"app":"DimmerG3","mac":"AB1122334455","gen":3})
        }
        1 => {
            assert_eq!(request["method"], "Light.Toggle");
            assert_eq!(request["params"]["id"], 0);
            json!({"was_on":false})
        }
        2 => {
            assert_eq!(request["method"], "Light.GetStatus");
            json!({"output":true,"brightness":65})
        }
        _ => unreachable!(),
    };
    json!({"id":request["id"],"result":result})
}

async fn toggle(device: DeviceEntry, broker: Mqtt) -> ShellyClient {
    let mut client = ShellyClient::connect(&device, &broker).await.unwrap();
    assert_eq!(
        client
            .set(crate::rpc::command(&json!({"action":"toggle"})).unwrap())
            .await
            .unwrap(),
        json!({"on":true,"brightness_pct":65})
    );
    client
}

fn verify_rpc_auth(
    auth_obj: &Value,
    realm: &str,
    password: &str,
    expected_nonce: &str,
    expected_nc: u64,
) -> bool {
    let Some(nonce) = auth_obj.get("nonce").and_then(Value::as_str) else {
        return false;
    };
    let Some(nc) = auth_obj.get("nc").and_then(Value::as_str) else {
        return false;
    };
    let Some(cnonce) = auth_obj.get("cnonce").and_then(Value::as_u64) else {
        return false;
    };
    let Some(resp) = auth_obj.get("response").and_then(Value::as_str) else {
        return false;
    };
    if nonce != expected_nonce || nc != format!("{expected_nc:08x}") {
        return false;
    }
    let hash = |s: &str| format!("{:x}", Sha256::digest(s.as_bytes()));
    let ha1 = hash(&format!("admin:{realm}:{password}"));
    let ha2 = hash("dummy_method:dummy_uri");
    let expected = hash(&format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}"));
    resp == expected
}

fn rpc_401(id: &Value, realm: &str, nonce: &str) -> Value {
    let challenge = json!({
        "auth_type": "digest",
        "nonce": nonce,
        "nc": 1,
        "realm": realm,
        "algorithm": "SHA-256"
    });
    json!({
        "id": id,
        "error": {
            "code": 401,
            "message": challenge.to_string()
        }
    })
}

// A minimal loopback broker using rumqttc's packet codec.
async fn packet(stream: &mut TcpStream, buf: &mut BytesMut) -> Packet {
    loop {
        match Packet::read(buf, 8192) {
            Ok(packet) => return packet,
            Err(rumqttc::mqttbytes::Error::InsufficientBytes(_)) => {
                assert!(stream.read_buf(buf).await.unwrap() > 0)
            }
            Err(e) => panic!("{e:?}"),
        }
    }
}

async fn write_publish(stream: &mut TcpStream, topic: &str, payload: &[u8], retain: bool) {
    let mut pub_pkt = rumqttc::Publish::new(topic, QoS::AtMostOnce, payload);
    pub_pkt.retain = retain;
    let mut out = BytesMut::new();
    pub_pkt.write(&mut out).unwrap();
    stream.write_all(&out).await.unwrap();
}

async fn accept_mqtt_and_subscribe(
    listener: &TcpListener,
) -> (TcpStream, BytesMut, String, String) {
    let mut stream = listener.accept().await.unwrap().0;
    let mut buf = BytesMut::new();
    let Packet::Connect(conn) = packet(&mut stream, &mut buf).await else {
        panic!("expected MQTT CONNECT");
    };
    assert!(
        conn.client_id.len() <= 23,
        "MQTT client id exceeds 23 bytes: {}",
        conn.client_id
    );
    stream.write_all(&[0x20, 2, 0, 0]).await.unwrap();
    let Packet::Subscribe(sub) = packet(&mut stream, &mut buf).await else {
        panic!("expected MQTT SUBSCRIBE");
    };
    assert_eq!(sub.filters[1].path, "hall/events/rpc");
    assert_eq!(sub.filters[2].path, "hall/online");
    let reply_topic = sub.filters[0].path.clone();
    let mut out = BytesMut::new();
    rumqttc::SubAck::new(
        sub.pkid,
        vec![rumqttc::SubscribeReasonCode::Success(QoS::AtMostOnce); 3],
    )
    .write(&mut out)
    .unwrap();
    stream.write_all(&out).await.unwrap();
    (stream, buf, conn.client_id, reply_topic)
}

#[tokio::test]
async fn udp_ignores_unrelated_replies_and_malformed_json_and_keeps_timeout() {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut device = dimmer(Transport::Udp);
    device.udp_port = Some(socket.local_addr().unwrap().port());
    let peer = tokio::spawn(async move {
        let mut buf = [0; 2048];
        for step in [0, 0, 1, 2] {
            let (n, addr) = socket.recv_from(&mut buf).await.unwrap();
            let req: Value = serde_json::from_slice(&buf[..n]).unwrap();
            socket.send_to(b"{malformed json", addr).await.unwrap();
            socket
                .send_to(br#"{"id":-1,"error":{"code":404}}"#, addr)
                .await
                .unwrap();
            socket
                .send_to(response(&req, step).to_string().as_bytes(), addr)
                .await
                .unwrap();
        }
    });
    toggle(device, Mqtt::default()).await;
    peer.await.unwrap();

    // Malformed packets alone must not hang past the RPC timeout.
    let timeout_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut timeout_device = dimmer(Transport::Udp);
    timeout_device.udp_port = Some(timeout_sock.local_addr().unwrap().port());
    let bad_peer = tokio::spawn(async move {
        let mut buf = [0; 2048];
        if let Ok((_, addr)) = timeout_sock.recv_from(&mut buf).await {
            let _ = timeout_sock.send_to(b"not json at all", addr).await;
        }
    });
    let err = ShellyClient::connect_with_timeouts(
        &timeout_device,
        &Mqtt::default(),
        Duration::from_secs(1),
        Duration::from_millis(120),
    )
    .await
    .err()
    .expect("should time out when peer sends only malformed JSON");
    assert!(err.to_string().contains("timed out"), "{err}");
    bad_peer.await.unwrap();
}

#[tokio::test]
async fn websocket_controls_ignores_malformed_json_and_filters_telemetry_notifications() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut device = dimmer(Transport::Websocket);
    device.host = listener.local_addr().unwrap().to_string();
    let (gate_tx, mut gate_rx) = tokio::sync::mpsc::channel::<()>(2);

    let peer = tokio::spawn(async move {
        let mut ws = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        for step in 0..3 {
            let request: Value =
                serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
            ws.send(Message::text("{broken json")).await.unwrap();
            ws.send(Message::text(response(&request, step).to_string()))
                .await
                .unwrap();
        }
        // Send malformed JSON + telemetry-only light:0 NotifyStatus; neither should wake changed().
        ws.send(Message::text("{not valid json")).await.unwrap();
        ws.send(Message::text(
            r#"{"method":"NotifyStatus","params":{"light:0":{"id":0,"apower":11.5,"voltage":120.2,"temperature":{"tC":41.2}}}}"#,
        ))
        .await
        .unwrap();
        // Wait for client test to assert telemetry-only did not wake changed(), then send real output change.
        gate_rx.recv().await.unwrap();
        ws.send(Message::text(
            r#"{"method":"NotifyStatus","params":{"light:0":{"output":false}}}"#,
        ))
        .await
        .unwrap();
        // Send NotifyFullStatus with light:0; must wake changed().
        gate_rx.recv().await.unwrap();
        ws.send(Message::text(
            r#"{"method":"NotifyFullStatus","params":{"light:0":{"id":0,"apower":0.0}}}"#,
        ))
        .await
        .unwrap();
        // Session must remain healthy for another status call.
        let req: Value =
            serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
        assert_eq!(req["method"], "Light.GetStatus");
        ws.send(Message::text(
            json!({"id": req["id"], "result": {"output": false, "brightness": 65}}).to_string(),
        ))
        .await
        .unwrap();
    });

    let mut client = toggle(device, Mqtt::default()).await;
    // Telemetry-only NotifyStatus and malformed JSON must not wake changed().
    assert!(
        timeout(Duration::from_millis(120), client.changed())
            .await
            .is_err(),
        "telemetry-only NotifyStatus or malformed JSON should be ignored"
    );
    gate_tx.send(()).await.unwrap();
    timeout(Duration::from_secs(2), client.changed())
        .await
        .unwrap()
        .unwrap();
    gate_tx.send(()).await.unwrap();
    timeout(Duration::from_secs(2), client.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        client.status().await.unwrap(),
        json!({"on": false, "brightness_pct": 65})
    );
    peer.await.unwrap();
}

#[tokio::test]
async fn rpc_401_reuses_nc_recovers_stale_nonce_and_rejects_bad_or_missing_password() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let peer = tokio::spawn(async move {
        // Connection 1: valid password -> 401 -> nc=1 -> reuse nc=2 -> stale nonce -> 401 nonce-2 -> nc=1.
        let mut ws = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let req0: Value =
            serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
        assert!(req0.get("auth").is_none());
        ws.send(Message::text(
            rpc_401(&req0["id"], "shelly-ws", "nonce-1").to_string(),
        ))
        .await
        .unwrap();

        let req0_retry: Value =
            serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
        assert!(verify_rpc_auth(
            &req0_retry["auth"],
            "shelly-ws",
            "good-pass",
            "nonce-1",
            1
        ));
        ws.send(Message::text(
            json!({"id": req0_retry["id"], "result": {"app": "DimmerG3", "mac":"AB1122334455","gen": 3}}).to_string(),
        ))
        .await
        .unwrap();

        // Next call reuses nonce-1 with nc=2 without a new 401!
        let req1: Value =
            serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
        assert!(verify_rpc_auth(
            &req1["auth"],
            "shelly-ws",
            "good-pass",
            "nonce-1",
            2
        ));
        ws.send(Message::text(
            json!({"id": req1["id"], "result": {"output": true, "brightness": 50}}).to_string(),
        ))
        .await
        .unwrap();

        // Next call sends nonce-1 nc=3 -> peer declares nonce stale with 401 nonce-2.
        let req2: Value =
            serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
        assert!(verify_rpc_auth(
            &req2["auth"],
            "shelly-ws",
            "good-pass",
            "nonce-1",
            3
        ));
        ws.send(Message::text(
            rpc_401(&req2["id"], "shelly-ws", "nonce-2").to_string(),
        ))
        .await
        .unwrap();

        let req2_retry: Value =
            serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
        assert!(verify_rpc_auth(
            &req2_retry["auth"],
            "shelly-ws",
            "good-pass",
            "nonce-2",
            1
        ));
        ws.send(Message::text(
            json!({"id": req2_retry["id"], "result": {"was_on": true}}).to_string(),
        ))
        .await
        .unwrap();
        drop(ws);

        // Connection 2: bad password -> 401 on initial, 401 on retry.
        let mut ws_bad = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let r0: Value =
            serde_json::from_slice(&ws_bad.next().await.unwrap().unwrap().into_data()).unwrap();
        ws_bad
            .send(Message::text(
                rpc_401(&r0["id"], "shelly-ws", "nonce-3").to_string(),
            ))
            .await
            .unwrap();
        let r1: Value =
            serde_json::from_slice(&ws_bad.next().await.unwrap().unwrap().into_data()).unwrap();
        assert!(!verify_rpc_auth(
            &r1["auth"],
            "shelly-ws",
            "good-pass",
            "nonce-3",
            1
        ));
        ws_bad
            .send(Message::text(
                rpc_401(&r1["id"], "shelly-ws", "nonce-4").to_string(),
            ))
            .await
            .unwrap();
        drop(ws_bad);

        // Connection 3: missing password -> 401 on initial, client fails immediately without retry.
        let mut ws_empty = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let r0: Value =
            serde_json::from_slice(&ws_empty.next().await.unwrap().unwrap().into_data()).unwrap();
        ws_empty
            .send(Message::text(
                rpc_401(&r0["id"], "shelly-ws", "nonce-5").to_string(),
            ))
            .await
            .unwrap();
    });

    let mut device = dimmer(Transport::Websocket);
    device.host = addr.clone();
    device.password = "good-pass".into();
    let mut client = ShellyClient::connect(&device, &Mqtt::default())
        .await
        .unwrap();
    assert_eq!(
        client.status().await.unwrap(),
        json!({"on": true, "brightness_pct": 50})
    );
    client
        .send_command(crate::rpc::command(&json!({"action": "toggle"})).unwrap())
        .await
        .unwrap();
    drop(client);

    // Bad password
    device.password = "wrong-secret-password".into();
    let bad_err = ShellyClient::connect(&device, &Mqtt::default())
        .await
        .err()
        .expect("bad password must fail");
    assert!(matches!(shelly_error(&bad_err), Some(ShellyError::Auth(_))));
    assert!(!bad_err.to_string().contains("wrong-secret-password"));

    // Missing password
    device.password.clear();
    let empty_err = ShellyClient::connect(&device, &Mqtt::default())
        .await
        .err()
        .expect("missing password must fail");
    assert!(matches!(
        shelly_error(&empty_err),
        Some(ShellyError::Auth(_))
    ));

    peer.await.unwrap();
}

#[tokio::test]
async fn rpc_non_401_error_includes_sanitized_message_safely() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut device = dimmer(Transport::Websocket);
    device.host = listener.local_addr().unwrap().to_string();

    let peer = tokio::spawn(async move {
        let mut ws = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let req0: Value =
            serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
        ws.send(Message::text(response(&req0, 0).to_string()))
            .await
            .unwrap();
        let req1: Value =
            serde_json::from_slice(&ws.next().await.unwrap().unwrap().into_data()).unwrap();
        ws.send(Message::text(
            json!({
                "id": req1["id"],
                "error": {"code": -109, "message": "Output\r\nnot\tcalibrated"}
            })
            .to_string(),
        ))
        .await
        .unwrap();
    });

    let mut client = ShellyClient::connect(&device, &Mqtt::default())
        .await
        .unwrap();
    let err = client
        .send_command(crate::rpc::command(&json!({"on": true})).unwrap())
        .await
        .unwrap_err();
    assert!(matches!(
        shelly_error(&err),
        Some(ShellyError::RpcRejected { code: -109, .. })
    ));
    assert_eq!(
        err.to_string(),
        "Light.Set rejected (code -109): Output not calibrated"
    );
    peer.await.unwrap();
}

#[tokio::test]
async fn mqtt_subscribes_before_rpc_and_never_retains_commands() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let broker = Mqtt {
        broker_host: "127.0.0.1".into(),
        broker_port: listener.local_addr().unwrap().port(),
        ..Default::default()
    };
    let peer = tokio::spawn(async move {
        let (mut stream, mut buf, _client_id, reply_topic) =
            accept_mqtt_and_subscribe(&listener).await;
        for step in [0, 0, 1, 2] {
            let Packet::Publish(msg) = packet(&mut stream, &mut buf).await else {
                panic!()
            };
            assert_eq!(msg.topic, "hall/rpc");
            assert!(!msg.retain);
            let req: Value = serde_json::from_slice(&msg.payload).unwrap();
            let topic = format!("{}/rpc", req["src"].as_str().unwrap());
            assert_eq!(topic, reply_topic);
            write_publish(
                &mut stream,
                &topic,
                response(&req, step).to_string().as_bytes(),
                false,
            )
            .await;
        }
        // Keep the connection open until the client consumes its last reply.
        assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
    });

    let mut device = dimmer(Transport::Mqtt);
    device.host.clear();
    toggle(device, broker).await;
    peer.await.unwrap();
}

#[tokio::test]
async fn mqtt_handles_retained_and_live_online_and_ignores_malformed_events() {
    // Part 1: retained online=false must fail immediately (not skipped as retained).
    let listener1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let broker1 = Mqtt {
        broker_host: "127.0.0.1".into(),
        broker_port: listener1.local_addr().unwrap().port(),
        ..Default::default()
    };
    let peer1 = tokio::spawn(async move {
        let (mut stream, mut buf, _, _) = accept_mqtt_and_subscribe(&listener1).await;
        // Wait for GetDeviceInfo publish, then deliver retained online=false.
        let Packet::Publish(_) = packet(&mut stream, &mut buf).await else {
            panic!();
        };
        write_publish(&mut stream, "hall/online", b"false", true).await;
        // Keep socket open until the client processes the publish and disconnects.
        let _ = stream.read(&mut [0]).await;
    });
    let mut device = dimmer(Transport::Mqtt);
    device.host.clear();
    let err = ShellyClient::connect(&device, &broker1)
        .await
        .err()
        .expect("retained online=false must report offline");
    assert!(err.to_string().contains("Shelly offline"), "{err}");
    peer1.await.unwrap();

    // Part 2: retained online=true, retained events, malformed JSON, telemetry-only are ignored;
    // live online=true triggers refresh; live online=false tears down session as offline.
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let broker2 = Mqtt {
        broker_host: "127.0.0.1".into(),
        broker_port: listener2.local_addr().unwrap().port(),
        ..Default::default()
    };
    let (gate_tx, mut gate_rx) = tokio::sync::mpsc::channel::<()>(2);
    let peer2 = tokio::spawn(async move {
        let (mut stream, mut buf, _, reply_topic) = accept_mqtt_and_subscribe(&listener2).await;
        // Retained online=true and retained event right after subscribe.
        write_publish(&mut stream, "hall/online", b"true", true).await;
        write_publish(
            &mut stream,
            "hall/events/rpc",
            br#"{"method":"NotifyStatus","params":{"light:0":{"output":true}}}"#,
            true,
        )
        .await;
        let Packet::Publish(msg) = packet(&mut stream, &mut buf).await else {
            panic!();
        };
        let req: Value = serde_json::from_slice(&msg.payload).unwrap();
        write_publish(
            &mut stream,
            &reply_topic,
            response(&req, 0).to_string().as_bytes(),
            false,
        )
        .await;

        // Send malformed JSON and telemetry-only event: neither should wake changed().
        write_publish(&mut stream, "hall/events/rpc", b"{not json", false).await;
        write_publish(
            &mut stream,
            "hall/events/rpc",
            br#"{"method":"NotifyStatus","params":{"light:0":{"apower":5.0}}}"#,
            false,
        )
        .await;

        // Gate 1: send live online=true -> must wake changed() to refresh!
        gate_rx.recv().await.unwrap();
        write_publish(&mut stream, "hall/online", b"true", false).await;

        // Gate 2: send live online=false -> must fail with Shelly offline!
        gate_rx.recv().await.unwrap();
        write_publish(&mut stream, "hall/online", b"false", false).await;
        let _ = stream.read(&mut [0]).await;
    });

    let mut client = ShellyClient::connect(&device, &broker2).await.unwrap();
    assert!(
        timeout(Duration::from_millis(120), client.changed())
            .await
            .is_err(),
        "retained online=true, retained events, malformed JSON, and telemetry-only must not wake changed()"
    );
    gate_tx.send(()).await.unwrap();
    timeout(Duration::from_secs(2), client.changed())
        .await
        .unwrap()
        .expect("live online=true must trigger refresh");

    gate_tx.send(()).await.unwrap();
    let offline_err = timeout(Duration::from_secs(2), client.changed())
        .await
        .unwrap()
        .expect_err("live online=false must return offline error");
    assert!(
        offline_err.to_string().contains("Shelly offline"),
        "{offline_err}"
    );
    drop(client);
    timeout(Duration::from_secs(2), peer2)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn authenticates_legacy_and_current_challenges_without_exposing_password() {
    for (nonce, expected) in [
        (
            json!(1625053638),
            "d70c68ef436d812170274bacb23c89044f406b2b9dc8f291355fe84b9a481bf8",
        ),
        (
            json!("base64-nonce"),
            "ce447de8f25e46b46a79967a74a80b3385266ac2cdeb005a7e3b467362b21e4e",
        ),
    ] {
        let challenge = json!({"auth_type":"digest","algorithm":"SHA-256",
                "realm":"dimmer","nonce":nonce,"nc":1});
        let auth = auth(&challenge, "password", 313273957).unwrap();
        assert_eq!(auth["nonce"], nonce);
        assert_eq!(auth["nc"], "00000001");
        assert_eq!(auth["username"], "admin");
        assert_eq!(auth["response"], expected);
        assert!(!auth.to_string().contains("password"));
    }
    assert!(auth(&json!({}), "", 1).is_err());
}

#[tokio::test]
async fn embedded_mqtt_routes_requests_and_replies_under_shelly() {
    let (publisher, recorder) = plugin_sdk_rs::DevicePublisher::recording("plugin.shelly");
    let (bus, _) = tokio::sync::broadcast::channel(8);
    let broker = Mqtt {
        embedded: Some(Embedded {
            publisher,
            bus: bus.clone(),
        }),
        ..Default::default()
    };
    let mut device = dimmer(Transport::Mqtt);
    device.mqtt_topic = "shelly/test".into();
    let task = tokio::spawn(async move { ShellyClient::connect(&device, &broker).await });
    let request = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(request) = recorder.published_on("shelly/test/rpc").pop() {
                break request;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let source = request["src"].as_str().unwrap();
    assert!(source.starts_with("shelly/"));
    for (topic, reply) in [
        (
            "shelly/other/rpc".to_owned(),
            json!({"id":request["id"],"result":{}}),
        ),
        (format!("{source}/rpc"), response(&request, 0)),
    ] {
        bus.send(std::sync::Arc::new(rumqttc::Publish::new(
            topic,
            QoS::AtMostOnce,
            reply.to_string(),
        )))
        .unwrap();
    }
    assert_eq!(task.await.unwrap().unwrap().mac, "ab1122334455");
}
