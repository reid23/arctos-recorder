//! HTTP client for the base station's camera API.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::Result;
use protocol::{CameraStats, Instructions, Registration, Timestamp, api};
use reqwest::Client;
use tokio::sync::watch;

use crate::clock::Clock;

/// For requests answered right away.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct BaseStation {
    http: Client,
    /// e.g. `http://10.42.0.1:7700`; changes when the base station is
    /// rediscovered.
    url: Arc<RwLock<String>>,
    camera: String,
    registered: watch::Sender<()>,
}

impl BaseStation {
    pub fn new(url: String, camera: String) -> Self {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .build()
            .expect("build HTTP client");
        BaseStation {
            http,
            url: Arc::new(RwLock::new(url)),
            camera,
            registered: watch::Sender::new(()),
        }
    }

    pub fn set_url(&self, url: String) {
        *self.url.write().unwrap() = url;
    }

    pub fn url(&self) -> String {
        self.url.read().unwrap().clone()
    }

    pub fn camera(&self) -> &str {
        &self.camera
    }

    /// Changes each time the camera registers, as it does after losing the
    /// base station. A base station that went away (unplugged, say) leaves
    /// connections to it hanging rather than failing, so long-lived ones are
    /// remade on each change.
    pub fn registrations(&self) -> watch::Receiver<()> {
        self.registered.subscribe()
    }

    pub fn stream_url(&self) -> String {
        let ws = self.url.read().unwrap().replacen("http", "ws", 1);
        format!("{ws}{}", api::stream(&self.camera))
    }

    /// Estimates the offset to the base station's clock from the fastest of
    /// several round trips.
    pub async fn sync_clock(&self, clock: &Clock) -> Result<()> {
        let mut best: Option<(i64, i64)> = None;
        for _ in 0..8 {
            let sent = Clock::boottime_micros();
            let remote: Timestamp = self.get(api::TIME).await?;
            let received = Clock::boottime_micros();
            let round_trip = received - sent;
            if best.is_none_or(|(rtt, _)| round_trip < rtt) {
                best = Some((round_trip, remote.0 - (sent + received) / 2));
            }
        }
        let (round_trip, offset) = best.expect("at least one sample");
        clock.set_offset(offset);
        tracing::debug!("clock offset {offset}µs (round trip {round_trip}µs)");
        match clock.set_system_clock() {
            Ok(Some(off)) => tracing::info!(
                "set the system clock to the base station's; it was {:.1}s off",
                off as f64 / 1e6
            ),
            Ok(None) => {}
            Err(error) => tracing::warn!("setting the system clock: {error}"),
        }
        Ok(())
    }

    pub async fn register(&self, registration: &Registration) -> Result<()> {
        self.http
            .put(self.endpoint(&api::camera(&self.camera)))
            .json(registration)
            .send()
            .await?
            .error_for_status()?;
        self.registered.send_replace(());
        Ok(())
    }

    /// The base station's instructions, answered as soon as they change or
    /// after [`api::INSTRUCTIONS_WAIT`]; at once by base stations that don't
    /// wait.
    pub async fn instructions(&self, stats: &CameraStats) -> Result<Instructions> {
        Ok(self
            .http
            .post(self.endpoint(&api::waiting_instructions(&self.camera)))
            .json(stats)
            .timeout(api::INSTRUCTIONS_WAIT + REQUEST_TIMEOUT)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        Ok(self
            .http
            .get(self.endpoint(path))
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.url.read().unwrap())
    }
}
