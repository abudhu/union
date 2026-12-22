//! Explicit Mac-only rehearsal: pinned video, one local event source and an
//! ephemeral logical desktop. No network addresses, OS input sink or log of keys.
use super::*;
use crate::loopback::{check_cycles, send_cycles};
use std::{cell::Cell, future::pending};
use union_client_macos::{
    interaction::{Driver, interaction},
    native::InputWindow,
};
use union_net::{HostRunOutcome, InputLab, LogicalDesktop};

const CYCLES: usize = 20;

pub(crate) fn run_input() -> Result<String, String> {
    let units = pinned_fixture()?;
    let runtime = runtime()?;
    let result = runtime.block_on(async {
        let lab = InputLab::new().map_err(stringify)?;
        let work = exercise(&lab, &units).await;
        settled(work, lab.shutdown().await.map_err(stringify))
    });
    runtime.shutdown_timeout(Duration::ZERO);
    result
}

async fn exercise(lab: &InputLab, units: &[AccessUnit]) -> Result<String, String> {
    let (host, client) = lab.pair().await.map_err(stringify)?;
    let ((writer, clock), reader) = timeout(JOIN_LIMIT, async {
        tokio::try_join!(prepare_sender(host.data()), accept_video(client.data()))
    })
    .await
    .map_err(|_| "open local input video deadline")??;
    let (input, driver) = interaction(client).map_err(stringify)?;
    let mut desktop = LogicalDesktop::default();
    let (mut window, output) = InputWindow::new(&reader, input, desktop.observer())?;
    let (stop, cancelled) = oneshot::channel();
    let ack = Arc::new(Notify::new());
    let worker_ack = ack.clone();
    let runtime = tokio::runtime::Handle::current();
    let worker = tokio::task::spawn_blocking(move || {
        runtime.block_on(decode(reader, output, worker_ack, cancelled))
    });
    let mut report = ViewReport::default();
    let mut acknowledged = 0;
    let work = drive_lab(
        driver,
        host.run_logical(&mut desktop, pending(), || true),
        send_cycles(writer, clock, units, CYCLES),
        || worker.is_finished(),
        |client| {
            report.present = window.turn(client)?;
            if report.present.enqueued > acknowledged {
                acknowledged = report.present.enqueued;
                ack.notify_one();
            }
            Ok(())
        },
    );
    let work = timeout(Duration::from_secs(65), work)
        .await
        .unwrap_or_else(|_| Err("local input playback deadline".into()));
    drop(stop);
    let closed = window.close();
    let work = settled(work, join_decoder(Some(worker), &mut report).await);
    let mut handoff = union_client_macos::native::HandoffReport::default();
    let sent = settled(work, closed.map(|report| handoff = report))?;
    let decoded = report.decode.ok_or("missing local decoder report")?;
    check_cycles(sent, &decoded, CYCLES)?;
    let state = desktop.observer().snapshot();
    if report.present.enqueued != sent
        || report.present.displayed_image_observations == 0
        || state.held_count() != 0
        || state.presses != state.releases + state.cleanup_releases
    {
        return Err("incomplete local image or input cleanup".into());
    }
    Ok(format!(
        concat!(
            "{{\"ok\":true,\"mode\":\"local_input_window\",\"enqueued\":{},\"logical_events\":{},",
            "\"presses\":{},\"releases\":{},\"cleanup_releases\":{},\"text_scalars\":{},",
            "\"wheel_x\":{},\"wheel_y\":{},\"hover_entries\":{},\"entries_with_prior_app\":{},",
            "\"clean_exits\":{},\"settled_exits\":{},\"restore_attempts\":{},\"restore_requests_accepted\":{},",
            "\"foreground_verified\":false,\"windows_delivery\":false}}"
        ),
        sent,
        state.events,
        state.presses,
        state.releases,
        state.cleanup_releases,
        state.text_scalars,
        state.wheel.0,
        state.wheel.1,
        handoff.entries,
        handoff.with_prior,
        handoff.exits,
        handoff.settled,
        handoff.attempted,
        handoff.accepted
    ))
}

async fn drive_lab(
    driver: Driver,
    receiver: impl Future<Output = Result<HostRunOutcome, SessionFailure>>,
    sender: impl Future<Output = Result<usize, String>>,
    decoder_finished: impl Fn() -> bool,
    mut turn: impl FnMut(&ClientConnection) -> Result<(), String>,
) -> Result<usize, String> {
    let mut window = Ok(());
    let sent_ok = Cell::new(None);
    let send = async {
        let result = sender.await;
        sent_ok.set(Some(result.is_ok()));
        result
    };
    let view = driver.run_viewer(|client| {
        // On failure the decoder can be blocked waiting for an enqueue ACK.
        // Do not keep control of a frozen picture while waiting for its EOF.
        if sent_ok.get().is_some_and(|ok| !ok || decoder_finished()) {
            return false;
        }
        window = turn(client);
        window.is_ok()
    });
    let (host, control, sent) = tokio::join!(receiver, view, send);
    let host = match host {
        Ok(HostRunOutcome::ControlEnded) => Ok(()),
        Ok(_) => Err("local receiver stopped before the viewer".into()),
        Err(error) => Err(format!("logical receiver: {error}")),
    };
    let control = control.map_err(|error| format!("input control: {error}"));
    settled(settled(settled(sent, window), host), control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use union_core::video::Record;

    #[tokio::test(start_paused = true)]
    #[ignore = "requires the pinned local synthetic fixture, no UI or system sockets"]
    async fn unread_video_stops_held_input_without_waiting_for_decoder_ack() {
        use union_client_macos::interaction::{Event, Modifiers};
        use union_core::focus::{LocalFocus, LocalFocusEpisode};
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(FIXTURE);
        let units =
            crate::loopback::verified_units(&crate::read_fixture(&path, FIXTURE_BYTES).unwrap())
                .unwrap();
        let lab = InputLab::new().unwrap();
        let (host, client) = lab.pair().await.unwrap();
        let ((writer, clock), reader) =
            tokio::try_join!(prepare_sender(host.data()), accept_video(client.data())).unwrap();
        let (mut input, driver) = interaction(client).unwrap();
        let mut desktop = LogicalDesktop::default();
        let observer = desktop.observer();
        let focus = LocalFocus {
            inside_video: true,
            native_drag: false,
            owned_episode: Some(LocalFocusEpisode(1)),
        };
        let mut pressed = false;
        let mut entered = false;
        let mut failed = false;
        let mut held = false;
        let sender = async {
            let sent = send_cycles(writer, clock, &units, 2).await;
            failed = sent.is_err();
            sent
        };
        let work = drive_lab(
            driver,
            host.run_logical(&mut desktop, pending(), || true),
            sender,
            || false,
            |_| {
                if !entered {
                    entered = input.hover_enter(focus);
                }
                if input.ready() && !pressed {
                    pressed = input.submit(
                        focus,
                        Modifiers::LEFT_SHIFT,
                        Event::Key {
                            code: 0x38,
                            pressed: true,
                        },
                    );
                }
                held |= observer.snapshot().held_count() == 1;
                Ok(())
            },
        );
        let error = timeout(Duration::from_secs(3), work)
            .await
            .expect("must not wait for a renderer")
            .unwrap_err();
        assert!(
            failed && held,
            "expected blocked video and a held key: {error}"
        );
        assert!(!input.ready());
        assert_eq!(observer.snapshot().held_count(), 0);
        assert_eq!(observer.snapshot().cleanup_releases, 1);
        drop(reader);
        lab.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    #[ignore = "requires the pinned local synthetic fixture, no UI or system sockets"]
    async fn repeated_fixture_keeps_one_ordered_video_lane_and_live_control() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(FIXTURE);
        let bytes = crate::read_fixture(&path, FIXTURE_BYTES).unwrap();
        let units = crate::loopback::verified_units(&bytes).unwrap();
        let lab = InputLab::new().unwrap();
        let (host, client) = lab.pair().await.unwrap();
        let outgoing = host.data();
        let mut desktop = LogicalDesktop::default();
        let video = async {
            let ((writer, clock), mut reader) =
                tokio::try_join!(prepare_sender(outgoing), accept_video(client.data())).unwrap();
            let receive = async {
                let mut count = 0_usize;
                assert!(matches!(
                    reader.receive().await.unwrap().unwrap().record(),
                    Record::Config(_)
                ));
                while let Some(record) = reader.receive().await.unwrap() {
                    let Record::AccessUnit(au) = record.record() else {
                        panic!("unexpected reconfiguration")
                    };
                    assert_eq!(au.meta().sequence, count as u64);
                    if count.is_multiple_of(PICTURES) {
                        assert!(au.meta().keyframe);
                    }
                    count += 1;
                }
                count
            };
            let (sent, received) = tokio::join!(send_cycles(writer, clock, &units, 2), receive);
            assert_eq!(sent.unwrap(), 2 * PICTURES);
            assert_eq!(received, 2 * PICTURES);
            assert!(client.live_info().is_some());
            client.shutdown().await.unwrap();
        };
        let (end, ()) = tokio::join!(host.run_logical(&mut desktop, pending(), || true), video);
        assert_eq!(end.unwrap(), HostRunOutcome::ControlEnded);
        lab.shutdown().await.unwrap();
    }
}
