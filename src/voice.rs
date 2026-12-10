pub const PROGRESS_STEPS: u8 = 12;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct VoiceProgress {
    pub message_id: i64,
    pub elapsed: u32,
    pub duration: u32,
    pub filled: Option<u8>,
    pub speed: &'static str,
}

#[cfg(unix)]
pub use ipc::VoicePlayer;

#[cfg(unix)]
mod ipc {
    use std::{future, io, os::fd::OwnedFd, process::Stdio, time::Duration};

    use futures_util::StreamExt;
    use serde::Deserialize;
    use serde_json::json;
    use tokio::{
        io::AsyncWriteExt,
        net::{
            UnixStream,
            unix::{OwnedReadHalf, OwnedWriteHalf},
        },
        time::timeout,
    };
    use tokio_util::codec::{FramedRead, LinesCodec};

    use super::{PROGRESS_STEPS, VoiceProgress};

    const SPEEDS: [(f64, &str); 5] = [
        (1.0, "1×"),
        (1.25, "1.25×"),
        (1.5, "1.5×"),
        (1.75, "1.75×"),
        (2.0, "2×"),
    ];
    const IPC_TIMEOUT: Duration = Duration::from_millis(150);

    #[derive(Deserialize)]
    struct PropertyChange {
        event: String,
        id: u64,
        data: Option<f64>,
    }

    pub struct VoicePlayer {
        message_id: i64,
        position: f64,
        duration: f64,
        speed: usize,
        reader: FramedRead<OwnedReadHalf, LinesCodec>,
        writer: OwnedWriteHalf,
        connected: bool,
    }

    impl VoicePlayer {
        pub async fn prepare(message_id: i64, duration: u32) -> io::Result<(Self, Stdio)> {
            let (client, player) = std::os::unix::net::UnixStream::pair()?;
            client.set_nonblocking(true)?;
            let (reader, mut writer) = UnixStream::from_std(client)?.into_split();
            // The child receives the other end as fd 0. No socket file is needed.
            timeout(
                IPC_TIMEOUT,
                writer.write_all(
                    concat!(
                        "{\"command\":[\"observe_property\",1,\"time-pos\"]}\n",
                        "{\"command\":[\"observe_property\",2,\"duration\"]}\n",
                    )
                    .as_bytes(),
                ),
            )
            .await??;
            let voice = Self {
                message_id,
                position: 0.0,
                duration: f64::from(duration),
                speed: 0,
                reader: FramedRead::new(reader, LinesCodec::new_with_max_length(4096)),
                writer,
                connected: true,
            };
            Ok((voice, Stdio::from(OwnedFd::from(player))))
        }

        pub fn progress(&self) -> VoiceProgress {
            let duration = self.duration.ceil() as u32;
            let elapsed = self.position.floor() as u32;
            VoiceProgress {
                message_id: self.message_id,
                elapsed: if duration > 0 {
                    elapsed.min(duration)
                } else {
                    elapsed
                },
                duration,
                filled: (self.duration > 0.0).then(|| {
                    (self.position / self.duration * f64::from(PROGRESS_STEPS))
                        .clamp(0.0, f64::from(PROGRESS_STEPS)) as u8
                }),
                speed: SPEEDS[self.speed].1,
            }
        }

        pub async fn changed(&mut self) {
            if !self.connected {
                return future::pending().await;
            }
            let previous = self.progress();
            while let Some(Ok(line)) = self.reader.next().await {
                let Ok(change) = serde_json::from_str::<PropertyChange>(&line) else {
                    continue;
                };
                if change.event != "property-change" {
                    continue;
                }
                let Some(seconds) = change
                    .data
                    .filter(|value| value.is_finite() && *value >= 0.0)
                else {
                    continue;
                };
                match change.id {
                    1 => self.position = seconds,
                    2 if seconds > 0.0 => self.duration = seconds,
                    _ => {}
                }
                // Redraw at one-second or bar-cell boundaries, rather than on every mpv tick.
                if self.progress() != previous {
                    return;
                }
            }
            self.connected = false;
        }

        pub async fn change_speed(&mut self, step: isize) -> io::Result<()> {
            let next = self.speed.saturating_add_signed(step).min(SPEEDS.len() - 1);
            if self.connected && next != self.speed {
                let command = format!(
                    "{}\n",
                    json!({"command": ["set_property", "speed", SPEEDS[next].0]})
                );
                timeout(IPC_TIMEOUT, self.writer.write_all(command.as_bytes())).await??;
                self.speed = next;
            }
            Ok(())
        }
    }
}
