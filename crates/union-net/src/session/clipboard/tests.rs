use super::*;
use union_core::wire::MAX_CLIPBOARD_TEXT_BYTES;

const BOTH: Directions = Directions {
    send: true,
    receive: true,
};
const SEND: Directions = Directions {
    send: true,
    receive: false,
};
const RECEIVE: Directions = Directions {
    send: false,
    receive: true,
};
const TICK: Duration = Duration::from_millis(10);

async fn ready(host: &mut ClipboardLink, client: &mut ClipboardLink) -> (Directions, Directions) {
    for _ in 0..100 {
        let h = host.update(Some(1)).unwrap();
        let c = client.update(Some(1)).unwrap();
        if let (Some((a, h)), Some((b, c))) = (h, c) {
            assert_eq!(a, b);
            assert!(!host.synchronized() && !client.synchronized());
            return (h, c);
        }
        sleep(TICK).await;
    }
    panic!("no paired episode")
}

async fn activate(
    host: &mut ClipboardLink,
    client: &mut ClipboardLink,
) -> (Directions, Directions) {
    let directions = ready(host, client).await;
    host.mark_baseline().unwrap();
    client.mark_baseline().unwrap();
    for _ in 0..100 {
        sleep(TICK).await;
        host.update(Some(1)).unwrap();
        client.update(Some(1)).unwrap();
        if host.synchronized() && client.synchronized() {
            return directions;
        }
    }
    panic!("no bilateral baseline")
}

async fn deliver(sender: &mut ClipboardLink, receiver: &mut ClipboardLink) -> TextFrame {
    for _ in 0..100 {
        sleep(TICK).await;
        assert!(sender.update(Some(1)).unwrap().is_some());
        assert!(receiver.update(Some(1)).unwrap().is_some());
        if let Some(frame) = receiver.receive().unwrap() {
            return frame;
        }
    }
    panic!("missing frame")
}

fn offer(id: u64, text: impl Into<String>) -> TextFrame {
    TextFrame::Offer {
        id,
        text: text.into(),
    }
}

#[tokio::test(start_paused = true)]
async fn only_one_live_interactive_claim_and_only_the_requested_subset() {
    for lab in [InputLab::new().unwrap(), InputLab::new_video().unwrap()] {
        let (host, client) = lab.pair().await.unwrap();
        assert!(host.clipboard(BOTH).is_none());
        assert!(client.clipboard(BOTH).is_none());
        drop((host, client));
        lab.shutdown().await.unwrap();
    }

    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    assert!(host.clipboard(Directions::default()).is_none());
    assert!(client.clipboard(Directions::default()).is_none());
    let mut h = host.clipboard(BOTH).unwrap();
    let mut c = client.clipboard(SEND).unwrap();
    assert!(client.clipboard(SEND).is_none());
    assert_eq!(activate(&mut h, &mut c).await, (RECEIVE, SEND));
    assert!(client.lease_id().is_none());
    h.send(TextFrame::Request { id: 8 }).unwrap();
    assert!(matches!(
        deliver(&mut h, &mut c).await,
        TextFrame::Request { id: 8 }
    ));
    c.send(TextFrame::Ack {
        id: 8,
        accepted: false,
    })
    .unwrap();
    assert!(matches!(
        deliver(&mut c, &mut h).await,
        TextFrame::Ack {
            id: 8,
            accepted: false
        }
    ));
    assert!(h.send(offer(9, "forbidden direction")).is_err());
    drop(h);
    assert!(host.clipboard(BOTH).is_none());
    assert!(client.live_info().is_some());
    drop((host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn bilateral_baselines_gate_data_and_exact_installed_stamps_follow_revocation() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut h = host.clipboard(RECEIVE).unwrap();
    let mut c = client.clipboard(BOTH).unwrap();
    let check = h.paste_check();
    assert_eq!(ready(&mut h, &mut c).await, (RECEIVE, SEND));
    h.mark_baseline().unwrap();
    sleep(TICK).await;
    assert!(h.ready() && c.ready());
    assert!(!h.synchronized() && !c.synchronized());
    assert!(c.stamp(7).is_none());

    // The first offer follows the marker immediately on the same stream.
    c.mark_baseline().unwrap();
    let first = c.stamp(7).unwrap();
    c.send(offer(7, "after both baselines")).unwrap();
    sleep(TICK).await;
    assert!(h.synchronized());
    assert!(h.stamp(7).is_none(), "cannot send in this direction");
    h.installed(7, 10);
    assert!(check.installed(first).is_none(), "not yet delivered");
    assert!(matches!(
        h.receive().unwrap(),
        Some(TextFrame::Offer { id: 7, .. })
    ));
    h.installed(8, 11);
    assert!(check.installed(first).is_none());
    h.installed(7, 12);
    assert_eq!(check.clone().installed(first), Some(12));
    for wrong in [
        PasteStamp {
            source: first.source + 1,
            ..first
        },
        PasteStamp {
            target: first.target + 1,
            ..first
        },
        PasteStamp { id: 8, ..first },
    ] {
        assert!(check.installed(wrong).is_none());
    }

    c.update(None).unwrap();
    sleep(TICK).await;
    assert!(check.installed(first).is_none(), "late remote pause");
    activate(&mut h, &mut c).await;
    let next = c.stamp(7).unwrap();
    assert_ne!(next, first);
    c.send(offer(7, "new episode")).unwrap();
    assert!(matches!(
        deliver(&mut c, &mut h).await,
        TextFrame::Offer { id: 7, .. }
    ));
    h.installed(7, 13);
    assert!(check.installed(first).is_none());
    assert_eq!(check.installed(next), Some(13));
    drop(h);
    assert!(check.installed(next).is_none());
    drop((host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn unilateral_baseline_does_not_grant_permission_to_send() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut h = host.clipboard(SEND).unwrap();
    let mut c = client.clipboard(BOTH).unwrap();
    assert_eq!(ready(&mut h, &mut c).await, (SEND, RECEIVE));
    h.mark_baseline().unwrap();
    assert!(h.send(offer(1, "too early")).is_err());
    assert!(client.live_info().is_some());
    drop((host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn mismatch_and_absent_peer_fail_only_the_optional_stream() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut h = host.clipboard(RECEIVE).unwrap();
    let mut c = client.clipboard(RECEIVE).unwrap();
    for _ in 0..100 {
        assert!(c.update(Some(1)).unwrap().is_none());
        if h.update(Some(1)).is_err() {
            break;
        }
        sleep(TICK).await;
    }
    assert!(h.update(Some(1)).is_err());
    sleep(TICK).await;
    assert!(c.update(Some(1)).is_err());
    assert!(client.live_info().is_some());
    drop((host, client));
    lab.shutdown().await.unwrap();

    for enabled_host in [false, true] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, client) = lab.pair().await.unwrap();
        let mut ticket = if enabled_host {
            host.clipboard(BOTH)
        } else {
            client.clipboard(BOTH)
        }
        .unwrap();
        assert!(ticket.update(Some(0)).unwrap().is_none());
        sleep(STARTUP).await;
        assert!(ticket.update(Some(0)).is_err());
        assert!(client.live_info().is_some());
        drop((host, client));
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn untrusted_header_rejected_without_waiting_for_the_declared_body() {
    for fault in ["oversize", "wrong session", "zero ID", "wrong direction"] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, client) = lab.pair().await.unwrap();
        let mut h = host.clipboard(BOTH).unwrap();
        let (mut send, _receive) = client.link.0.open_bi().await.unwrap();
        let mut packet = [0; 57];
        packet[..4].copy_from_slice(b"DU\x01\x01");
        packet[4..20].copy_from_slice(&client.info().session);
        packet[27] = 1; // generation
        packet[51] = if fault == "wrong direction" { 2 } else { 1 };
        packet[56] = 1; // commit the request mask
        send.write_all(&packet).await.unwrap();
        packet[3] = 5; // offer
        packet[35] = 1;
        packet[43] = 1;
        packet[51] = 1;
        packet[55] = 4;
        match fault {
            "oversize" => packet[52..56].copy_from_slice(&u32::MAX.to_be_bytes()),
            "wrong session" => packet[4] ^= 1,
            "zero ID" => packet[51] = 0,
            _ => {}
        }
        send.write_all(&packet[..56]).await.unwrap();
        // No state, body, commit or FIN. The header alone must be enough to
        // reject these faults, not the much longer partial-read deadline.
        for _ in 0..10 {
            if h.update(Some(1)).is_err() {
                break;
            }
            sleep(TICK).await;
        }
        assert!(h.update(Some(1)).is_err(), "{fault}");
        assert!(client.live_info().is_some());
        drop((host, client));
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn first_copy_immediately_after_the_final_echo_and_maximum_fragmented_utf8() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut h = host.clipboard(BOTH).unwrap();
    let mut c = client.clipboard(BOTH).unwrap();
    // The host operator can poll on a plain worker without Tokio installed.
    std::thread::scope(|scope| {
        scope
            .spawn(|| assert!(h.update(Some(1)).unwrap().is_none()))
            .join()
            .unwrap();
    });
    let mut marked = [false; 2];
    let mut sent = [false; 2];
    let mut received = [false; 2];
    for _ in 0..100 {
        for (i, link) in [&mut h, &mut c].into_iter().enumerate() {
            if link.update(Some(1)).unwrap().is_some() {
                if !marked[i] {
                    link.mark_baseline().unwrap();
                    marked[i] = true;
                }
                if link.synchronized() && !sent[i] {
                    link.send(offer(1, "")).unwrap();
                    sent[i] = true;
                }
                if let Some(frame) = link.receive().unwrap() {
                    assert!(matches!(frame, TextFrame::Offer { id: 1, text } if text.is_empty()));
                    received[i] = true;
                }
            }
        }
        if received == [true; 2] {
            break;
        }
        sleep(TICK).await;
    }
    assert_eq!(received, [true; 2]);
    // Two bytes + two bytes, no Unicode normalization or newline translation.
    let sample = "é\r\n".repeat(MAX_CLIPBOARD_TEXT_BYTES as usize / 4);
    c.send(offer(2, sample.as_str())).unwrap();
    assert!(
        matches!(deliver(&mut c, &mut h).await, TextFrame::Offer { id: 2, text } if text == sample)
    );
    h.send(TextFrame::Ack {
        id: 2,
        accepted: true,
    })
    .unwrap();
    assert!(matches!(
        deliver(&mut h, &mut c).await,
        TextFrame::Ack {
            id: 2,
            accepted: true
        }
    ));
    drop((host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn native_recheck_catches_an_entire_pause_and_reused_local_token_between_ticks() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut h = host.clipboard(BOTH).unwrap();
    let mut c = client.clipboard(BOTH).unwrap();
    activate(&mut h, &mut c).await;
    c.send(offer(1, "queued")).unwrap();
    sleep(TICK).await;
    assert!(h.update(Some(1)).unwrap().is_some());
    assert!(c.update(None).unwrap().is_none());
    assert!(c.update(Some(1)).unwrap().is_none());
    sleep(Duration::from_millis(75)).await;
    assert!(!h.ready());
    assert!(h.receive().unwrap().is_none());
    assert!(h.update(Some(1)).unwrap().is_none());
    activate(&mut h, &mut c).await;
    assert!(h.receive().unwrap().is_none());
    c.send(offer(2, "fresh")).unwrap();
    assert!(matches!(
        deliver(&mut c, &mut h).await,
        TextFrame::Offer { id: 2, .. }
    ));
    // An owner can detect an interruption without ever polling while paused.
    assert!(h.update(Some(2)).unwrap().is_none());
    sleep(TICK).await;
    assert!(c.update(Some(1)).unwrap().is_none());
    drop((host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn heartbeat_dispatched_at_expiry_cannot_renew_a_buffered_episode() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut h = host.clipboard(BOTH).unwrap();
    let mut c = client.clipboard(BOTH).unwrap();
    activate(&mut h, &mut c).await;
    c.send(offer(1, "old")).unwrap();
    sleep(TICK).await;
    assert_eq!(h.pending().unwrap(), Some(1));
    let (scope, deadline) = {
        let mut slot = h.0.shared.lock();
        let lane = slot.as_mut().unwrap().as_mut().unwrap();
        (lane.inbound().unwrap(), lane.peer_until.unwrap())
    };
    tokio::time::sleep_until(deadline).await;
    // Dispatch an already-decoded heartbeat, bypassing the earlier poll check.
    {
        let mut slot = h.0.shared.lock();
        let lane = slot.as_mut().unwrap().as_mut().unwrap();
        lane.state(scope, true).unwrap();
        lane.state(scope, true).unwrap();
    }
    assert!(h.receive().unwrap().is_none());
    assert!(h.update(Some(1)).unwrap().is_none());
    activate(&mut h, &mut c).await;
    assert!(h.receive().unwrap().is_none());
    drop((host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn partial_copy_is_aborted_on_pause_and_expired_echo_cannot_revive_it() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let mut h = host.clipboard(BOTH).unwrap();
    let mut c = client.clipboard(BOTH).unwrap();
    activate(&mut h, &mut c).await;
    // The host grants only 16 KiB on this stream. Retire a partially written
    // offer, drain its cancelled suffix, and reuse the same ordered stream.
    c.send(offer(1, "a".repeat(MAX_CLIPBOARD_TEXT_BYTES as usize)))
        .unwrap();
    for _ in 0..10 {
        assert!(c.update(None).unwrap().is_none());
        sleep(TICK).await;
        h.update(Some(1)).unwrap();
        assert!(h.receive().unwrap().is_none());
    }
    activate(&mut h, &mut c).await;
    h.send(offer(2, "in flight")).unwrap();
    sleep(IO_LIMIT).await;
    assert!(!c.ready());
    assert!(c.update(Some(1)).unwrap().is_none());
    activate(&mut h, &mut c).await;
    assert!(c.receive().unwrap().is_none());
    c.send(offer(3, "new episode")).unwrap();
    assert!(matches!(
        deliver(&mut c, &mut h).await,
        TextFrame::Offer { id: 3, .. }
    ));
    drop(client);
    assert!(!c.ready());
    assert!(c.update(Some(1)).unwrap().is_none());
    sleep(TICK).await;
    assert!(!h.ready());
    drop(host);
    lab.shutdown().await.unwrap();
}
