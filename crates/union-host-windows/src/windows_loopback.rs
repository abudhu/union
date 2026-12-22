//! Opt-in one-generation probe. COM/MF and the single pending picture stay
//! on the supervised worker's owner thread; a separate Tokio worker services
//! both QUIC endpoints and host control even while a driver call blocks.
use super::{
    Activations, DURATION_US, EncoderEvidence, HardwareEncoder, Report, SIZE, STREAM_FRAMES, Stamp,
    measure_output, paint_frame, prepare_card, unexpected,
};
use crate::{
    loopback_outcome::{
        NativeFailure, NetworkFailure, TransferError, WriterStage, before_receiver_failure, joined,
        record_cleanup,
    },
    report::LoopbackProbe,
};
use std::{
    cell::Cell,
    fmt::Display,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{oneshot, watch},
    time::{Instant as AsyncInstant, timeout_at},
};
use union_core::{
    video::{Record, VideoReceiver, VideoScope},
    wire::CAP_VIDEO,
};
use union_host_windows::writer::{ProducerWriter, WriterError};
use union_net::{
    ClientConnection, DataKind, DataWriter, EnrolledPeer, Identity, PeerCertificate, Role,
    SessionConfig, SessionListener, VideoClock, VideoReader,
};
use windows::core::Result;

struct Signals {
    ready: oneshot::Sender<DataWriter>,
    first: oneshot::Receiver<()>,
    finished: oneshot::Receiver<()>,
    receiver_failed: watch::Sender<bool>,
    live: Arc<AtomicBool>,
}

#[derive(Default)]
struct NetworkCleanup {
    io: Vec<String>,
    control_and_listener: Vec<String>,
}

pub(super) fn run(
    owner: &mut Activations<'_>,
    report: &mut Report,
    overall: Instant,
    evidence: &mut EncoderEvidence,
) -> Result<()> {
    let mut nv12 = prepare_card(report)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(net_error)?;
    let (ready, wait_ready) = oneshot::channel();
    let (first, wait_first) = oneshot::channel();
    let (finished, wait_finished) = oneshot::channel();
    let (receiver_failed, mut writer_abort) = watch::channel(false);
    let live = Arc::new(AtomicBool::new(false));
    let deadline = AsyncInstant::from_std(overall);
    let signals = Signals {
        ready,
        first: wait_first,
        finished: wait_finished,
        receiver_failed,
        live: live.clone(),
    };
    let mut network_cleanup = NetworkCleanup::default();
    let (native, network) = std::thread::scope(|scope| {
        // Keep already observed cleanup errors even if this worker panics.
        let network_cleanup = &mut network_cleanup;
        let network = std::thread::Builder::new()
            .name("union-local-video".into())
            .spawn_scoped(scope, move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .enable_time()
                    .build()
                    .map_err(|error| format!("network runtime: {error}"))?
                    .block_on(loopback(deadline, signals, network_cleanup))
            })
            .map_err(net_error)?;
        let native = (|| {
            let lane = runtime
                .block_on(bounded(deadline, wait_ready))
                .map_err(|_| TransferError::Handoff("loopback readiness deadline"))?
                .map_err(|_| TransferError::Handoff("loopback readiness channel closed"))?;
            let clock = VideoClock::new();
            let mut writer = ProducerWriter::bind(lane, clock).map_err(net_error)?;
            // B2 authorizes only its initial generation for this probe; no restart.
            let generation = writer.scope().video_generation;
            if generation != 1 {
                return Err(unexpected("wrong initial video generation").into());
            }
            if !live.load(Ordering::Acquire) {
                return Err(TransferError::Handoff("no live initial video generation"));
            }
            let mut encoder = HardwareEncoder::start(owner, generation, SIZE, overall, evidence)?;
            let transfer = (|| {
                let mut first = Some(first);
                for sequence in 0..STREAM_FRAMES {
                    // The card is scratch storage; stamp each actual variant before
                    // drawing it, from the exact epoch installed on the typed lane.
                    let stamp = Stamp {
                        capture_us: clock
                            .now_us()
                            .map_err(|error| unexpected(&format!("capture clock: {error:?}")))?,
                        duration_us: DURATION_US,
                    };
                    paint_frame(&mut nv12, report, generation, sequence);
                    if writer.begin(stamp).map_err(net_error)? != sequence {
                        return Err(unexpected("native and writer sequence disagree").into());
                    }
                    let authority_lost = Cell::new(false);
                    const LOST: &str = "authenticated loopback retired during native work";
                    let produced = encoder
                        .encode(&nv12, stamp, overall, evidence, || {
                            if !live.load(Ordering::Acquire) {
                                authority_lost.set(true);
                                return Err(unexpected(LOST));
                            }
                            writer.check_submission().map_err(net_error)
                        })
                        .map_err(|error| {
                            if authority_lost.get() {
                                TransferError::Handoff(LOST)
                            } else {
                                error.into()
                            }
                        })?;
                    measure_output(report, generation, sequence, stamp, &produced)?;
                    if let Some(first) = first.take() {
                        first.send(()).map_err(|()| {
                            TransferError::Handoff("loopback receiver stopped before bootstrap")
                        })?;
                    }
                    // Serial by ownership: the only Produced is consumed by this
                    // exact future. No next native call until delivery completes.
                    runtime.block_on(writer_step(
                        deadline,
                        &mut writer_abort,
                        WriterStage::Publish,
                        writer.publish(produced),
                    ))?;
                }
                Ok(())
            })();
            if let Err(error) = transfer {
                let retired = writer.cancel();
                encoder.close(evidence);
                drop(encoder);
                if retired.is_ok() && evidence.cleanup_errors.is_empty() {
                    record_cleanup(
                        &mut evidence.cleanup_errors,
                        "retired writer ticket release",
                        writer.release_after_native_close(),
                    );
                }
                record_cleanup(&mut evidence.cleanup_errors, "writer retirement", retired);
                return Err(error);
            }
            encoder.retire(overall, evidence)?;
            report
                .synthetic_stream
                .as_mut()
                .expect("stream report")
                .retired_generations = 1;
            report.h264_sample_layout = Some("avcc".into());
            report.encoder_drained = true;
            runtime.block_on(writer_step(
                deadline,
                &mut writer_abort,
                WriterStage::Finish,
                writer.finish(),
            ))?;
            finished.send(()).map_err(|()| {
                TransferError::Handoff("loopback receiver stopped before writer finish")
            })?;
            Ok(())
        })();
        // The owners of `first` and `finished` have gone out of scope so all error
        // paths wake the receiver. Join even on encoder failure, before COM exits.
        Ok::<_, windows::core::Error>((native, network.join()))
    })?;
    network_cleanup
        .io
        .extend(network_cleanup.control_and_listener);
    let received = joined(
        native,
        network,
        network_cleanup.io,
        &mut evidence.cleanup_errors,
    )
    .map_err(|failure| match failure.original {
        Some(error) => windows::core::Error::new(error.code(), failure.detail),
        None => net_error(failure.detail),
    })?;
    if received.received_aus != STREAM_FRAMES
        || received.received_avcc_bytes != report.encoded_bytes
    {
        return Err(unexpected(
            "typed receiver and native output accounting disagree",
        ));
    }
    report.typed_loopback = Some(received);
    Ok(())
}

fn net_error(error: impl Display) -> windows::core::Error {
    unexpected(&format!("typed video loopback: {error}"))
}

type NetworkResult<T> = std::result::Result<T, TransferError<NetworkFailure>>;
type NativeTransfer = std::result::Result<(), TransferError<NativeFailure<windows::core::Error>>>;

async fn writer_step(
    deadline: AsyncInstant,
    failed: &mut watch::Receiver<bool>,
    stage: WriterStage,
    work: impl Future<Output = std::result::Result<(), WriterError>>,
) -> NativeTransfer {
    let result = before_receiver_failure(failed, bounded(deadline, work))
        .await
        .ok_or(TransferError::Handoff(stage.canceled_by_receiver()))?;
    let writer_failure = |error| TransferError::Operation(NativeFailure::Writer(stage, error));
    result
        .map_err(|error| writer_failure(net_error(error)))?
        .map_err(|error| writer_failure(net_error(error)))
}

fn receive_error(error: impl Display) -> TransferError<NetworkFailure> {
    TransferError::Operation(NetworkFailure::Receiver(error.to_string()))
}
async fn bounded<T>(
    deadline: AsyncInstant,
    future: impl Future<Output = T>,
) -> std::result::Result<T, String> {
    const TIMEOUT: &str = "loopback operation deadline";
    if AsyncInstant::now() >= deadline {
        return Err(TIMEOUT.into());
    }
    let result = timeout_at(deadline, future).await.map_err(|_| TIMEOUT)?;
    // A ready operation may be polled before its timer; don't accept it late.
    if AsyncInstant::now() >= deadline {
        return Err(TIMEOUT.into());
    }
    Ok(result)
}

async fn loopback(
    deadline: AsyncInstant,
    signals: Signals,
    cleanup: &mut NetworkCleanup,
) -> NetworkResult<LoopbackProbe> {
    const HOST: [u8; 16] = [1; 16];
    const CLIENT: [u8; 16] = [2; 16];
    let host = Identity::generate(Role::Host).map_err(text)?;
    let client = Identity::generate(Role::Client).map_err(text)?;
    let enroll = |id: &Identity| -> std::result::Result<EnrolledPeer, String> {
        let cert = id.public_peer();
        PeerCertificate::import(cert.role(), &cert.export())
            .and_then(|copy| copy.confirm(cert.fingerprint()))
            .map_err(text)
    };
    let host_pin = enroll(&host)?;
    let listener = SessionListener::bind_loopback(
        &host,
        &enroll(&client)?,
        SessionConfig {
            local: HOST,
            expected_peer: CLIENT,
            capabilities: CAP_VIDEO,
        },
    )
    .map_err(|error| format!("listener bind: {error}"))?;
    let Signals {
        ready,
        first,
        finished,
        receiver_failed,
        live,
    } = signals;
    let NetworkCleanup {
        io: io_cleanup,
        control_and_listener,
    } = cleanup;
    let result = async {
        let addr = listener.local_addr().map_err(text)?;
        let client_config = SessionConfig {
            local: CLIENT,
            expected_peer: HOST,
            capabilities: CAP_VIDEO,
        };
        let (host, client) = bounded(deadline, async {
            tokio::try_join!(
                listener.accept(),
                ClientConnection::connect(addr, &client, &host_pin, client_config)
            )
        })
        .await?
        .map_err(|error| format!("session handshake: {error}"))?;
        let info = host.info();
        let source = VideoScope {
            session_id: info.session,
            control_generation: info.generation,
            video_generation: info.generation,
        };
        let data = host.data();
        live.store(true, Ordering::Release);
        let io = async {
            let transfer = bounded(deadline, async {
                if client.info() != info {
                    return Err("loopback admissions disagree".to_owned().into());
                }
                let lane = data
                    .open(DataKind::Video)
                    .await
                    .map_err(|error| format!("open video lane: {error}"))?;
                ready
                    .send(lane)
                    .map_err(|_| TransferError::Handoff("native writer startup abandoned"))?;
                // Don't start VideoReader's per-record clock while the owner
                // is still activating the transform/Card for the first AU.
                first
                    .await
                    .map_err(|_| TransferError::Handoff("native first-output channel closed"))?;
                let reader = client
                    .data()
                    .accept()
                    .await
                    .map_err(receive_error)?
                    .into_video()
                    .map_err(receive_error)?;
                receive_generation(reader, source, finished, io_cleanup).await
            })
            .await
            .map_err(TransferError::from)
            .and_then(std::convert::identity);
            if matches!(
                transfer,
                Err(TransferError::Operation(NetworkFailure::Receiver(_)))
            ) {
                // Signal the observed receiver failure before intentional client
                // shutdown. A write error already returned by Quinn stays a
                // real operation failure with unknown causal order.
                receiver_failed.send_replace(true);
            }
            live.store(false, Ordering::Release);
            record_cleanup(io_cleanup, "client shutdown", client.shutdown().await);
            transfer
        };
        let control = async {
            // Client shutdown has a separate bounded grace period. The joined
            // local driver may not outlive the worker's outer process watchdog.
            let result = bounded(deadline + Duration::from_secs(2), host.run()).await;
            live.store(false, Ordering::Release);
            record_cleanup(
                control_and_listener,
                "host control shutdown",
                result.and_then(|ran| ran.map_err(text)),
            );
        };
        let (transfer, ()) = tokio::join!(io, control);
        transfer
    }
    .await;
    record_cleanup(
        control_and_listener,
        "listener shutdown",
        listener.shutdown().await,
    );
    result
}

fn text(error: impl Display) -> String {
    error.to_string()
}

async fn receive_generation(
    mut reader: VideoReader,
    source: VideoScope,
    finished: oneshot::Receiver<()>,
    cleanup: &mut Vec<String>,
) -> NetworkResult<LoopbackProbe> {
    if reader.scope() != source {
        return Err(receive_error("wrong typed reader scope"));
    }
    let mut receiver = VideoReceiver::new(source)
        .map_err(|error| receive_error(format_args!("core video receiver: {error:?}")))?;
    let result = async {
        let header = reader
            .receive()
            .await
            .map_err(receive_error)?
            .ok_or_else(|| receive_error("EOF before bootstrap config"))?;
        let Record::Config(config) = header.record() else {
            return Err(receive_error("expected bootstrap config before IDR"));
        };
        if (config.meta().width, config.meta().height) != SIZE {
            return Err(receive_error("received wrong synthetic card dimensions"));
        }
        // Structural receipt only: no decoder submission or presentation.
        receiver
            .install_config(header.scope(), config)
            .map_err(|error| receive_error(format_args!("core video config: {error:?}")))?;
        let mut bytes = 0;
        for _ in 0..STREAM_FRAMES {
            let received = reader
                .receive()
                .await
                .map_err(receive_error)?
                .ok_or_else(|| receive_error("EOF before all synthetic AUs"))?;
            let Record::AccessUnit(au) = received.record() else {
                return Err(receive_error("expected ordered AU"));
            };
            receiver
                .accept(received.scope(), au)
                .map_err(|error| receive_error(format_args!("core video AU: {error:?}")))?;
            bytes += au.avcc().len() as u64;
        }
        // The application needn't poll EOF to ACK FIN. Allow the COM owner to
        // drain/close before sending FIN without spending a video read budget.
        finished
            .await
            .map_err(|_| TransferError::Handoff("native writer finish channel closed"))?;
        if reader.receive().await.map_err(receive_error)?.is_some() {
            return Err(receive_error("unexpected record after final AU"));
        }
        Ok(LoopbackProbe {
            received_aus: STREAM_FRAMES,
            received_avcc_bytes: bytes,
        })
    }
    .await;
    record_cleanup(
        cleanup,
        "core video retirement",
        receiver
            .retire(source)
            .map_err(|error| format!("{error:?}")),
    );
    result
}
