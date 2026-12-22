//! Explicit local test only: pin the pre-existing Phase A synthetic bytes,
//! then send them through the production B2/B3 APIs. Never reads a path from
//! the user or uses a credential store. The existing loopback is headless;
//! its separate opt-in own-window sibling lives in `window_probe`.
//! Run `union-client-macos --probe-stream-loopback --json` from the repo root.
//! Acceptance uses an external process watchdog as well as the Tokio
//! deadlines: an in-process timer cannot interrupt a stuck native VT call.
use std::{net::Ipv4Addr, path::Path, time::Duration};

use tokio::time::{Instant, sleep_until, timeout};
use union_client_macos::{
    h264::{AccessUnit, StreamParameters, access_units},
    stream::{Event, StreamReport, VideoConsumer},
};
use union_core::{
    video::{
        AccessUnit as WireAccessUnit, AuMeta, CodecConfig, ColorMatrix, ColorRange, ConfigMeta,
        VideoSender,
    },
    wire::{CAP_INPUT, CAP_VIDEO},
};
use union_net::{
    ClientConnection, DataKind, DataStreams, EnrolledPeer, HostConnection, Identity,
    PeerCertificate, Role, SessionConfig, SessionListener, VideoClock, VideoWriter,
};

use crate::window_probe::{accept_video, runtime, settled, stringify};

pub(crate) const FIXTURE: &str = "target/probes/LOCAL_MAC_SYNTHETIC_640x360_30.h264";
pub(crate) const FIXTURE_BYTES: usize = 732_028;
pub(crate) const SHA256: &str = "160dbb9bf35e0e2e04d9e6cf37c5ff78a12df425321d1734cab651e1406e2e7b";
pub(crate) const PICTURES: usize = 90;
const HOST: [u8; 16] = [1; 16];
const CLIENT: [u8; 16] = [2; 16];

unsafe extern "C" {
    fn union_fixture_sha256(bytes: *const u8, length: u32, digest: *mut u8);
}

pub(crate) fn verified_units(bytes: &[u8]) -> Result<Vec<AccessUnit>, String> {
    if bytes.len() != FIXTURE_BYTES {
        return Err(
            "loopback fixture byte count differs from the verified synthetic fixture".into(),
        );
    }
    let mut digest = [0; 32];
    // SAFETY: exact checked byte count fits u32; digest has CC_SHA256_DIGEST_LENGTH bytes.
    unsafe {
        union_fixture_sha256(bytes.as_ptr(), FIXTURE_BYTES as u32, digest.as_mut_ptr());
    }
    use std::fmt::Write;
    let actual = digest.iter().fold(String::with_capacity(64), |mut out, n| {
        write!(out, "{n:02x}").expect("String write is infallible");
        out
    });
    if actual != SHA256 {
        return Err("loopback fixture SHA-256 differs; no bytes sent".into());
    }
    let units = access_units(bytes)?;
    if units.len() != PICTURES
        || !units[0].idr
        || units.iter().any(|u| {
            u.parameters.generation != 1 || (u.parameters.width, u.parameters.height) != (640, 360)
        })
    {
        return Err("loopback requires the verified single-format 640x360 fixture".into());
    }
    Ok(units)
}

pub(crate) fn pinned_fixture() -> Result<Vec<AccessUnit>, String> {
    let bytes = super::read_fixture(Path::new(FIXTURE), FIXTURE_BYTES)?;
    verified_units(&bytes)
}

pub(crate) fn check_decode(sent: usize, r: &StreamReport) -> Result<(), String> {
    check_cycles(sent, r, 1)
}

pub(crate) fn check_cycles(sent: usize, r: &StreamReport, cycles: usize) -> Result<(), String> {
    let n = r.native;
    let quiescent = n.final_drain_ok
        && n.invalidation_completed
        && n.retained == n.released
        && n.callback_after_close == 0;
    if sent != PICTURES * cycles
        || r.received != sent
        || r.submitted != sent
        || r.completed != sent
        || n.decoded != sent
        || n.callbacks != sent
        || n.retained != sent
        || n.sample_waits != sent
        || r.keyframes == 0
        || r.following_reference_pictures < 2
        || !r.clean_eof
        || n.callback_errors != 0
        || n.callback_panics != 0
        || n.queue_overflow != 0
        || !n.hardware_verified
        || !quiescent
    {
        return Err(format!(
            "loopback hardware/ordered decode gate failed: sent={sent}, {r:?}"
        ));
    }
    Ok(())
}

pub(crate) fn run() -> Result<String, String> {
    let units = pinned_fixture()?;
    let (sent, r) = runtime()?.block_on(exchange(&units))?;
    check_decode(sent, &r)?;
    let n = r.native;
    Ok(format!(
        concat!(
            "{{\"ok\":true,\"mode\":\"headless_typed_loopback\",\"source\":\"LOCAL_MAC_SYNTHETIC\",",
            "\"fixture\":{},\"fixture_bytes\":{},\"fixture_sha256\":{},\"width\":640,\"height\":360,",
            "\"profile\":\"Baseline\",\"range\":\"limited\",\"declared_matrix\":\"BT.709 (untagged synthetic source; not a color fidelity claim)\",",
            "\"host_sent\":{},\"frames_received\":{},\"submitted\":{},\"completed\":{},\"decoded\":{},",
            "\"keyframes\":{},\"following_reference_pictures\":{},\"replaced_completed_images\":{},\"max_inflight\":1,",
            "\"hardware_required\":true,\"hardware_verified\":{},\"software_fallback\":false,",
            "\"callbacks\":{},\"asynchronous_callbacks\":{},\"callback_errors\":{},\"callback_panics\":{},\"callback_after_close\":{},\"queue_overflow\":{},",
            "\"retained_images\":{},\"released_images\":{},\"sample_waits\":{},\"final_drain_ok\":{},\"invalidation_completed\":{},\"shutdown_quiescent\":{},",
            "\"clean_eof\":{},\"host_joined\":true,\"endpoints_idle\":true,\"loopback_mtls\":true,",
            "\"enqueued\":0,\"presentation_verified\":false,\"windows_interoperability_verified\":false,",
            "\"bindings\":\"OFFLINE_SDK_BRIDGE_NOT_OBJC2\"}}"
        ),
        super::quote(FIXTURE),
        FIXTURE_BYTES, // pinned_fixture checked the exact byte count and hash.
        super::quote(SHA256),
        sent,
        r.received,
        r.submitted,
        r.completed,
        n.decoded,
        r.keyframes,
        r.following_reference_pictures,
        r.replaced_images,
        n.hardware_verified,
        n.callbacks,
        n.asynchronous_callbacks,
        n.callback_errors,
        n.callback_panics,
        n.callback_after_close,
        n.queue_overflow,
        n.retained,
        n.released,
        n.sample_waits,
        n.final_drain_ok,
        n.invalidation_completed,
        true, // check_decode verified quiescence.
        r.clean_eof
    ))
}

fn video_error(error: union_core::video::VideoError) -> String {
    format!("host video core: {error:?}")
}

fn enroll(id: &Identity) -> Result<EnrolledPeer, String> {
    let cert = id.public_peer();
    PeerCertificate::import(cert.role(), &cert.export())
        .map_err(stringify)?
        .confirm(cert.fingerprint())
        .map_err(stringify)
}

pub(crate) fn local_pair() -> Result<(SessionListener, Identity, EnrolledPeer), String> {
    disposable_pair(CAP_VIDEO)
}

pub(crate) fn focus_pair() -> Result<(SessionListener, Identity, EnrolledPeer), String> {
    disposable_pair(CAP_INPUT)
}

fn disposable_pair(capabilities: u32) -> Result<(SessionListener, Identity, EnrolledPeer), String> {
    let host = Identity::generate(Role::Host).map_err(stringify)?;
    let client = Identity::generate(Role::Client).map_err(stringify)?;
    let host_pin = enroll(&host)?;
    let listener = SessionListener::bind_loopback(
        &host,
        &enroll(&client)?,
        SessionConfig {
            local: HOST,
            expected_peer: CLIENT,
            capabilities,
        },
    )
    .map_err(stringify)?;
    Ok((listener, client, host_pin))
}

pub(crate) async fn connect_pair<'a>(
    listener: &'a SessionListener,
    client: &Identity,
    host_pin: &EnrolledPeer,
) -> Result<(HostConnection<'a>, ClientConnection), String> {
    let address = localhost(listener)?;
    timeout(Duration::from_secs(5), async {
        tokio::try_join!(
            listener.accept(),
            ClientConnection::connect(
                address,
                client,
                host_pin,
                SessionConfig {
                    local: CLIENT,
                    expected_peer: HOST,
                    capabilities: CAP_VIDEO
                }
            )
        )
    })
    .await
    .map_err(|_| "B2 loopback handshake deadline")?
    .map_err(stringify)
}

fn localhost(listener: &SessionListener) -> Result<std::net::SocketAddr, String> {
    let address = listener.local_addr().map_err(stringify)?;
    if address.ip() != Ipv4Addr::LOCALHOST {
        return Err("host did not bind IPv4 localhost".into());
    }
    Ok(address)
}

pub(crate) async fn connect_focus_pair<'a>(
    listener: &'a SessionListener,
    identity: &Identity,
    host_pin: &EnrolledPeer,
) -> Result<(HostConnection<'a>, ClientConnection), String> {
    let address = localhost(listener)?;
    // Do not cancel a successfully admitted client when accept fails. The
    // standard client owns finite connect/open deadlines even before admission.
    let (host, client) = tokio::join!(
        timeout(Duration::from_secs(5), listener.accept()),
        ClientConnection::connect(
            address,
            identity,
            host_pin,
            SessionConfig {
                local: CLIENT,
                expected_peer: HOST,
                capabilities: CAP_INPUT,
            }
        ),
    );
    let host = host
        .map_err(|_| "B2 focus accept deadline".to_owned())
        .and_then(|r| r.map_err(stringify));
    match (host, client) {
        (Ok(host), Ok(client)) => Ok((host, client)),
        (Err(error), Ok(client)) => settled(Err(error), client.shutdown().await.map_err(stringify)),
        (host, Err(error)) => settled(Err(stringify(error)), host.map(drop)),
    }
}

async fn exchange(units: &[AccessUnit]) -> Result<(usize, StreamReport), String> {
    let (listener, client, host_pin) = local_pair()?;
    let work = async {
        let (host, client) = connect_pair(&listener, &client, &host_pin).await?;
        let outgoing = host.data();
        let incoming = client.data();
        let exercise = async {
            // No detached application tasks. A failing pump drops the other
            // lane before explicit client shutdown; native retirement is RAII.
            let video = match timeout(Duration::from_secs(8), async {
                tokio::try_join!(send(outgoing, units), receive(incoming, &client))
            })
            .await
            {
                Ok(result) => result,
                Err(_) => Err("typed/native loopback transfer deadline".into()),
            };
            settled(video, client.shutdown().await.map_err(stringify))
        };
        let (host_end, video) = tokio::join!(host.run(), exercise);
        settled(video, host_end.map_err(stringify))
    }
    .await;
    settled(work, listener.shutdown().await.map_err(stringify))
}

pub(crate) async fn prepare_sender(data: DataStreams) -> Result<(VideoWriter, VideoClock), String> {
    let clock = VideoClock::new();
    let writer = data
        .open(DataKind::Video)
        .await
        .map_err(stringify)?
        .into_video(clock)
        .map_err(stringify)?;
    Ok((writer, clock))
}

async fn send(data: DataStreams, units: &[AccessUnit]) -> Result<usize, String> {
    let (writer, clock) = prepare_sender(data).await?;
    send_prepared(writer, clock, units).await
}

pub(crate) async fn send_prepared(
    writer: VideoWriter,
    clock: VideoClock,
    units: &[AccessUnit],
) -> Result<usize, String> {
    send_cycles(writer, clock, units, 1).await
}

pub(crate) async fn send_cycles(
    mut writer: VideoWriter,
    clock: VideoClock,
    units: &[AccessUnit],
    cycles: usize,
) -> Result<usize, String> {
    let scope = writer.scope();
    let mut sender = VideoSender::new(scope).map_err(video_error)?;
    let p = &units[0].parameters;
    // The local fixture has no VUI color description. This is the declared
    // matrix for this synthetic wire run, not measured source/presentation color.
    let conf = CodecConfig::new(
        ConfigMeta {
            generation: scope.video_generation,
            config_id: 1,
            width: 640,
            height: 360,
            range: ColorRange::Limited,
            matrix: ColorMatrix::Bt709,
        },
        &p.sps,
        &p.pps,
    )
    .map_err(video_error)?;
    let parameters = StreamParameters::validate(conf)?;
    writer
        .send_config(&mut sender, conf)
        .await
        .map_err(stringify)?;
    let start = Instant::now();
    let count = units.len() * cycles;
    for (index, unit) in units.iter().cycle().take(count).enumerate() {
        let slot_us = index as u64 * 1_000_000 / 30;
        let next_us = (index as u64 + 1) * 1_000_000 / 30;
        sleep_until(start + Duration::from_micros(slot_us)).await;
        let capture_us = clock.now_us().map_err(video_error)?;
        let au = WireAccessUnit::new(
            AuMeta {
                generation: scope.video_generation,
                config_id: 1,
                sequence: index as u64,
                capture_us,
                duration_us: (next_us - slot_us) as u32,
                keyframe: unit.idr,
            },
            &unit.avcc,
        )
        .map_err(video_error)?;
        parameters.check_picture(au)?;
        sender.offer(scope, capture_us, ()).map_err(video_error)?;
        let (ticket, ()) = sender
            .submit(scope, clock.now_us().map_err(video_error)?)
            .map_err(video_error)?
            .ok_or("host did not reserve the next synthetic submission")?;
        if let Err(failure) = writer.send_au(&mut sender, ticket, au).await {
            let cleanup = sender
                .retire(scope)
                .and_then(|()| sender.release_retired(ticket))
                .map_err(video_error);
            return settled(Err(failure.to_string()), cleanup);
        }
    }
    writer.finish().await.map_err(stringify)?;
    Ok(count)
}

async fn receive(data: DataStreams, control: &ClientConnection) -> Result<StreamReport, String> {
    let reader = accept_video(data).await?;
    let mut consumer = VideoConsumer::new(reader)?;
    loop {
        match consumer
            .receive()
            .await
            .map_err(|error| format!("{error}; {:?}", consumer.report()))?
        {
            Some(Event::Configured) => (),
            Some(Event::Decoded(expected)) => {
                let latest = consumer
                    .latest(control)
                    .ok_or("no current decoded image after completion")?;
                if latest.meta != expected || latest.as_pixel_buffer().is_null() {
                    return Err("unexpected latest image identity".into());
                }
            }
            None => break,
        }
    }
    if consumer.latest(control).is_some() {
        return Err("old image survived clean retirement".into());
    }
    Ok(consumer.report())
}

#[cfg(test)]
mod tests {
    use super::*;
    use union_net::SessionFailure;

    #[tokio::test]
    #[ignore = "explicit hardware-only test with the pinned local synthetic fixture"]
    async fn observed_control_close_revokes_the_still_owned_image() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(FIXTURE);
        let bytes = super::super::read_fixture(&fixture, FIXTURE_BYTES).unwrap();
        let units = verified_units(&bytes).unwrap();
        let (listener, identity, pin) = local_pair().unwrap();
        let (host, mut client) = connect_pair(&listener, &identity, &pin).await.unwrap();
        let decode_one = async {
            let reader = client.data().accept().await.unwrap().into_video().unwrap();
            let mut consumer = VideoConsumer::new(reader).unwrap();
            assert_eq!(consumer.receive().await.unwrap(), Some(Event::Configured));
            let Some(Event::Decoded(meta)) = consumer.receive().await.unwrap() else {
                panic!("expected one decoded synthetic IDR");
            };
            let frame = consumer.latest(&client).expect("available on live control");
            assert_eq!(frame.meta, meta);
            assert!(!frame.as_pixel_buffer().is_null());
            consumer
        };
        let (sent, mut consumer) = timeout(Duration::from_secs(5), async {
            tokio::join!(send(host.data(), &units[..1]), decode_one)
        })
        .await
        .expect("one-picture transfer deadline");
        assert_eq!(sent.unwrap(), 1);
        let snapshot = client.info();
        assert_eq!(client.live_info(), Some(snapshot));

        // Poll control first, then drop the owned host normally. Never poll
        // video EOF or retire its owner until after the authority assertion.
        let (closed, ()) = tokio::join!(biased; timeout(Duration::from_secs(2), client.receive()), async {
            drop(host);
        });
        let closed = closed.expect("control close deadline");
        let Err(SessionFailure::Connection(error)) = closed else {
            panic!("expected the owned peer's orderly connection close: {closed:?}");
        };
        assert_eq!(error.to_string(), "closed by peer: session ended (code 0)");
        assert_eq!(client.info(), snapshot, "historical metadata is unchanged");
        let before = consumer.report();
        assert!(before.native.hardware_verified && !before.native.invalidation_completed);
        assert_eq!(
            (
                before.completed,
                before.native.retained,
                before.native.released
            ),
            (1, 1, 0)
        );
        assert!(
            consumer.latest(&client).is_none(),
            "closed control exposed the still-owned image"
        );
        assert_eq!(client.live_info(), None);

        consumer.retire().unwrap();
        let after = consumer.report().native;
        assert!(after.final_drain_ok && after.invalidation_completed);
        assert_eq!(
            (
                after.decoded,
                after.callbacks,
                after.retained,
                after.released
            ),
            (1, 1, 1, 1)
        );
        assert_eq!(
            (
                after.callback_errors,
                after.callback_panics,
                after.callback_after_close,
                after.queue_overflow
            ),
            (0, 0, 0, 0)
        );
        client.shutdown().await.unwrap();
        listener.shutdown().await.unwrap();
        println!(
            "ordinary peer close: {error}; live image revoked before native retirement; {after:?}; endpoints idle"
        );
    }
}
