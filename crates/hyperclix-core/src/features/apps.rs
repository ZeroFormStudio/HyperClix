//! Phone recent apps, full app search and icons through Mirror's SDK service.
//!
//! Keeps one app-search channel per device session so repeated queries reuse
//! the same channel without re-running channel setup on the phone.

use std::time::Duration;

use anyhow::{Context, bail};

use crate::{
    Result,
    protocol::messages::mirror::{
        FrameDecoder, RecentApp, TYPE_RECENT_APPS, decode_recent_apps, recent_apps_request,
    },
    session::{Channel, ChannelEvent, Session},
};

const RECENT_APPS_SERVICE: &str = crate::protocol::service::RECENT_APPS;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PhoneApp {
    pub package: String,
    pub name: String,
    /// Encoded image bytes supplied by the phone.
    pub icon: Vec<u8>,
}

#[derive(Default)]
struct AppRuntime {
    channel: tokio::sync::Mutex<Option<Channel>>,
}

impl AppRuntime {
    async fn channel(&self, session: &Session) -> Result<Channel> {
        let mut slot = self.channel.lock().await;
        if let Some(channel) = slot.as_ref().filter(|channel| !channel.is_closed()) {
            return Ok(channel.clone());
        }
        *slot = None;
        let channel = session
            .open_channel(
                RECENT_APPS_SERVICE,
                crate::session::TRUST_PAIR,
                session.sdk_platform(),
            )
            .await?;
        tracing::info!(
            "[apps] session={} opened app channel id={}",
            session.log_id(),
            channel.id()
        );
        *slot = Some(channel.clone());
        Ok(channel)
    }

    async fn invalidate(&self, channel: &Channel) {
        let mut slot = self.channel.lock().await;
        if slot
            .as_ref()
            .is_some_and(|value| value.id() == channel.id())
        {
            *slot = None;
            let _ = channel.close().await;
        }
    }

    async fn request(
        &self,
        session: &Session,
        packet: Vec<u8>,
        response_type: u8,
    ) -> Result<Vec<u8>> {
        for attempt in 0..2 {
            let channel = tokio::time::timeout(RESPONSE_TIMEOUT, self.channel(session))
                .await
                .context("timed out opening apps channel")??;
            let mut incoming = channel.subscribe();
            tracing::info!(
                "[apps] session={} send type={} bytes={} channel={}",
                session.log_id(),
                packet.first().copied().unwrap_or(0),
                packet.len(),
                channel.id()
            );
            if let Err(error) = channel.send(&packet).await {
                self.invalidate(&channel).await;
                if attempt == 0 {
                    continue;
                }
                return Err(error);
            }
            let result = tokio::time::timeout(RESPONSE_TIMEOUT, async {
                let mut decoder = FrameDecoder::default();
                loop {
                    let bytes = match incoming
                        .recv()
                        .await
                        .context("failed waiting for phone app list")?
                    {
                        ChannelEvent::Data(bytes) => bytes,
                        ChannelEvent::Closed(reason) => bail!("app list channel closed: {reason}"),
                    };
                    for frame in decoder.feed(&bytes)? {
                        tracing::info!(
                            "[apps] recv type={} bytes={} channel={}",
                            frame.message_type,
                            frame.payload.len(),
                            channel.id()
                        );
                        if frame.message_type == response_type {
                            return Ok(frame.payload);
                        }
                    }
                }
            })
            .await
            .with_context(|| {
                format!(
                    "timed out waiting for phone app list session={}",
                    session.log_id()
                )
            })
            .and_then(|result| result);
            match result {
                Ok(payload) => return Ok(payload),
                Err(error) => {
                    let closed = channel.is_closed();
                    self.invalidate(&channel).await;
                    if attempt == 0 && closed {
                        continue;
                    }
                    return Err(error);
                }
            }
        }
        unreachable!("app request retry loop always returns")
    }
}

fn phone_apps(apps: Vec<RecentApp>) -> Vec<PhoneApp> {
    apps.into_iter()
        .map(|app| PhoneApp {
            package: app.package,
            name: app.name,
            icon: app.icon,
        })
        .collect()
}

impl Session {
    /// Returns the phone's recent apps (up to four entries). Pass an entry's
    /// package name to `open_app`.
    pub async fn recent_apps(&self) -> Result<Vec<PhoneApp>> {
        let runtime = self.extension::<AppRuntime>();
        let packet = recent_apps_request();
        let payload = runtime.request(self, packet, TYPE_RECENT_APPS).await?;
        let apps = decode_recent_apps(&payload)?;
        tracing::info!("[apps] recent count={}", apps.len());
        Ok(phone_apps(apps))
    }
}
