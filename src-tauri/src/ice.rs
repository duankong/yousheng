//! WebRTC connects to the local SFU or guest UDP forwarder. Iroh handles the
//! internet hop, so neither WebRTC endpoint needs public STUN/TURN discovery.
use bytes::Bytes;
use livekit_protocol::{signal_response::Message, SignalResponse};
use prost::Message as _;
use std::net::SocketAddrV4;

fn candidate(line: &str, target: SocketAddrV4) -> Option<String> {
    let mut fields: Vec<_> = line.split_ascii_whitespace().map(str::to_owned).collect();
    if fields.len() < 8 || !fields[2].eq_ignore_ascii_case("udp") {
        return None;
    }
    fields[4] = target.ip().to_string();
    fields[5] = target.port().to_string();
    // Strip related addresses; our endpoint is a local host candidate.
    fields[7] = "host".into();
    let mut i = 8;
    while i + 1 < fields.len() {
        if matches!(fields[i].as_str(), "raddr" | "rport") {
            fields.drain(i..i + 2);
        } else {
            i += 2;
        }
    }
    Some(fields.join(" "))
}

pub fn local_signal(bytes: Bytes, target: Option<SocketAddrV4>) -> Result<Option<Bytes>, String> {
    let mut signal = SignalResponse::decode(bytes.as_ref()).map_err(|e| e.to_string())?;
    match (&mut signal.message, target) {
        (Some(Message::Join(join)), _) => join.ice_servers.clear(),
        (Some(Message::Reconnect(reconnect)), _) => reconnect.ice_servers.clear(),
        (Some(Message::Offer(desc) | Message::Answer(desc)), Some(target)) => {
            let mut lines = Vec::new();
            for line in desc.sdp.lines() {
                if let Some(raw) = line.strip_prefix("a=candidate:") {
                    if let Some(c) = candidate(raw, target) {
                        lines.push(format!("a=candidate:{c}"));
                    }
                } else {
                    lines.push(line.to_owned());
                }
            }
            desc.sdp = lines.join("\r\n") + "\r\n";
        }
        (Some(Message::Trickle(trickle)), Some(target)) if !trickle.candidate_init.is_empty() => {
            let mut json: serde_json::Value =
                serde_json::from_str(&trickle.candidate_init).map_err(|e| e.to_string())?;
            if let Some(line) = json["candidate"].as_str().filter(|s| !s.is_empty()) {
                let Some(c) = candidate(line, target) else {
                    return Ok(None);
                };
                json["candidate"] = c.into();
                trickle.candidate_init = json.to_string();
            }
        }
        _ => return Ok(Some(bytes)),
    }
    Ok(Some(signal.encode_to_vec().into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn drops_unreachable_tcp_trickle_and_preserves_end_of_candidates() {
        assert!(local_signal(Bytes::from_static(&[0xff]), None).is_err());
        let target = "127.0.0.1:5000".parse().unwrap();
        let encode = |line: &str| -> Bytes {
            SignalResponse {
                message: Some(Message::Trickle(livekit_protocol::TrickleRequest {
                    candidate_init: serde_json::json!({"candidate":line,"sdpMid":"0"}).to_string(),
                    ..Default::default()
                })),
                ..Default::default()
            }
            .encode_to_vec()
            .into()
        };
        assert!(local_signal(
            encode("candidate:2 1 tcp 1 192.0.2.5 7881 typ host"),
            Some(target)
        )
        .unwrap()
        .is_none());
        let end = encode("");
        assert_eq!(local_signal(end.clone(), Some(target)).unwrap(), Some(end));
    }

    #[test]
    fn local_media_does_not_contact_public_stun_on_join_or_reconnect() {
        let servers = vec![livekit_protocol::IceServer {
            urls: vec!["stun:example.invalid".into()],
            ..Default::default()
        }];
        for message in [
            Message::Join(livekit_protocol::JoinResponse {
                ice_servers: servers.clone(),
                ..Default::default()
            }),
            Message::Reconnect(livekit_protocol::ReconnectResponse {
                ice_servers: servers.clone(),
                ..Default::default()
            }),
        ] {
            let data: Bytes = SignalResponse {
                message: Some(message),
            }
            .encode_to_vec()
            .into();
            for target in [None, Some("127.0.0.1:4000".parse().unwrap())] {
                let filtered = local_signal(data.clone(), target).unwrap().unwrap();
                let signal = SignalResponse::decode(filtered).unwrap();
                match signal.message.unwrap() {
                    Message::Join(join) => assert!(join.ice_servers.is_empty()),
                    Message::Reconnect(reconnect) => assert!(reconnect.ice_servers.is_empty()),
                    _ => panic!("unexpected signal"),
                }
            }
        }
    }
    #[test]
    fn rewrites_only_udp_address_and_preserves_ice_metadata() {
        let dest = "127.0.0.1:5678".parse().unwrap();
        assert_eq!(
            candidate(
                "candidate:1 1 udp 100 10.0.0.7 7882 typ srflx raddr 10.0.0.8 rport 1000 ufrag abc",
                dest
            )
            .unwrap(),
            "candidate:1 1 udp 100 127.0.0.1 5678 typ host ufrag abc"
        );
        assert!(candidate("candidate:1 1 tcp 1 127.0.0.1 7881 typ host", dest).is_none());
    }
}
