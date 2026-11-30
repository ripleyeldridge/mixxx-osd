use super::{PositionSnapshot, Tracker, protocol::Assembler};
use crate::receiver::PositionPublisher;
use alsa::seq::{Addr, EventType, PortCap, PortType, Seq};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// Owns a virtual duplex port so Mixxx can discover it as a controller.
/// READ capability is advertised for discovery only; no events are sent to Mixxx.
pub struct MidiPositionInput {
    address: (i32, i32),
    shutdown: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    publisher: PositionPublisher,
}

impl MidiPositionInput {
    pub fn start(publisher: PositionPublisher) -> Result<Self, String> {
        publisher.publish(PositionSnapshot::waiting());
        let shutdown = Arc::new(AtomicBool::new(false));
        let stopped = shutdown.clone();
        let updates = publisher.clone();
        let (ready, started) = mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("mixxx-osd-midi".into())
            .spawn(move || {
                let setup = (|| -> Result<(Seq, i32), String> {
                    let seq = Seq::open(None, None, true).map_err(|error| error.to_string())?;
                    let name = c"mixxx-osd Sync".to_owned();
                    #[cfg(debug_assertions)]
                    let name = std::env::var("MIXXX_OSD_TEST_MIDI_NAME")
                        .ok()
                        .map(std::ffi::CString::new)
                        .transpose()
                        .map_err(|_| "Invalid test MIDI name")?
                        .unwrap_or(name);
                    seq.set_client_name(&name)
                        .map_err(|error| error.to_string())?;
                    seq.set_client_pool_input(4096)
                        .map_err(|error| error.to_string())?;
                    let port = seq
                        .create_simple_port(
                            &name,
                            PortCap::READ
                                | PortCap::WRITE
                                | PortCap::SUBS_READ
                                | PortCap::SUBS_WRITE,
                            PortType::MIDI_GENERIC | PortType::APPLICATION,
                        )
                        .map_err(|error| error.to_string())?;
                    Ok((seq, port))
                })();
                match setup {
                    Ok((seq, port)) => {
                        let address = seq
                            .client_id()
                            .map(|client| (client, port))
                            .map_err(|error| error.to_string());
                        let success = address.is_ok();
                        let _ = ready.send(address);
                        if success {
                            read(&seq, &updates, &stopped);
                        }
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                }
            })
            .map_err(|error| {
                publisher.publish(PositionSnapshot::unavailable(error.to_string()));
                error.to_string()
            })?;
        match started.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(address)) => Ok(Self {
                address,
                shutdown,
                worker: Some(worker),
                publisher,
            }),
            result => {
                shutdown.store(true, Ordering::Release);
                let _ = worker.join();
                let error = match result {
                    Ok(Err(error)) => error,
                    _ => "MIDI input initialization did not complete".into(),
                };
                publisher.publish(PositionSnapshot::unavailable(error.clone()));
                Err(error)
            }
        }
    }

    pub fn address(&self) -> (i32, i32) {
        self.address
    }
}

impl Drop for MidiPositionInput {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.publisher.publish(PositionSnapshot::default());
    }
}

fn read(seq: &Seq, publisher: &PositionPublisher, shutdown: &AtomicBool) {
    let mut input = seq.input();
    if let Err(error) = input.set_input_buffer_size(32768) {
        publisher.publish(PositionSnapshot::unavailable(error.to_string()));
        return;
    }
    let mut tracker = Tracker::new();
    let mut assembler = Assembler::default();
    let mut fragment_source: Option<Addr> = None;
    let mut active_source: Option<Addr> = None;
    let mut last_valid = None;
    while !shutdown.load(Ordering::Acquire) {
        // Bound each batch, including under a flood, so shutdown is responsive.
        for _ in 0..64 {
            match input.event_input() {
                Ok(event) if event.get_type() == EventType::Sysex => {
                    let source = event.get_source();
                    if active_source.is_some_and(|active| active != source)
                        && last_valid.is_some_and(|at: Instant| at.elapsed() < super::STALE_AFTER)
                    {
                        continue;
                    }
                    if fragment_source != Some(source) {
                        assembler = Assembler::default();
                        fragment_source = Some(source);
                    }
                    if let Some(bytes) = event.get_ext() {
                        assembler.push(bytes, |report| {
                            let now = Instant::now();
                            if active_source.is_some_and(|active| active != source) {
                                tracker = Tracker::new();
                            }
                            if tracker.apply(report, now) {
                                active_source = Some(source);
                                last_valid = Some(now);
                                publisher.publish(tracker.snapshot.clone());
                            }
                        });
                    }
                }
                Ok(_) => {}
                Err(error) if error.errno() == libc::EAGAIN => break,
                Err(error) => {
                    publisher.publish(PositionSnapshot::unavailable(error.to_string()));
                    return;
                }
            }
        }
        tracker.refresh(Instant::now());
        publisher.publish(tracker.snapshot.clone());
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        position::{
            PositionStatus,
            protocol::{Report, encode},
        },
        receiver::{Receiver, ReceiverConfig},
    };

    #[tokio::test]
    #[ignore = "requires an accessible ALSA sequencer (/dev/snd/seq)"]
    async fn native_alsa_round_trip_reports_position_and_marks_it_stale() {
        let mut config = ReceiverConfig::new("test-fixture-only").unwrap();
        config.address.set_port(0);
        let receiver = Receiver::bind(config).await.unwrap();
        let mut updates = receiver.subscribe();
        let bridge = MidiPositionInput::start(receiver.position_publisher()).unwrap();
        let sender = Seq::open(None, None, true).unwrap();
        sender.set_client_name(c"mixxx-osd Test Sender").unwrap();
        let port = sender
            .create_simple_port(c"test", PortCap::READ, PortType::MIDI_GENERIC)
            .unwrap();
        let bytes = encode(Report {
            deck: 1,
            session: 12,
            sequence: 1,
            loaded: true,
            playing: true,
            position_ms: 42_500,
            duration_ms: 120_000,
            rate_x10000: 10_000,
            contribution: None,
            identity: None,
            metadata: None,
        })
        .unwrap();
        let mut event = alsa::seq::Event::new_ext(EventType::Sysex, &bytes[..]);
        event.set_source(port);
        event.set_direct();
        event.set_dest(Addr {
            client: bridge.address().0,
            port: bridge.address().1,
        });
        sender.event_output_direct(&mut event).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if updates.borrow().position.decks[0]
                    .as_ref()
                    .is_some_and(|deck| deck.position_ms == 42_500)
                {
                    break;
                }
                updates.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if updates.borrow().position.status == PositionStatus::Stale {
                    break;
                }
                updates.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        drop(bridge);
        assert_eq!(updates.borrow().position.status, PositionStatus::Disabled);
    }
}
