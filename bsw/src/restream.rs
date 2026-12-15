//! Restreams a camera's locally stitched live preview over RTMP (when
//! stitching in the cloud, the cloud server restreams instead), or to a
//! virtual camera.

use std::sync::Arc;
use std::time::Duration;

use stitching::restream::{self, Destination};

use crate::hub::{CameraLink, Hub};
use crate::server::Feed;
use crate::settings::{Settings, Stitching};
use crate::virtual_camera::AudioSink;

#[derive(Clone, PartialEq)]
enum Target {
    Rtmp { destination: Destination, bitrate: f64 },
    /// A v4l2loopback device.
    VirtualCamera(String),
}

pub async fn run(hub: Arc<Hub>, camera: String, link: Arc<CameraLink>) {
    let target = |settings: &Settings| {
        if let Some(device) = settings.virtual_camera(&camera) {
            return Some(Target::VirtualCamera(device.to_owned()));
        }
        let destination = settings.stream_destination(&camera)?;
        (settings.stitching == Stitching::Local).then_some(Target::Rtmp {
            destination,
            bitrate: settings.live.bitrate,
        })
    };
    let audio_url = Feed::Audio.url(&camera);
    let mut settings = hub.settings.subscribe();
    loop {
        let target_now = target(&settings.borrow_and_update());
        let changed = async {
            while settings.changed().await.is_ok() {
                if target(&settings.borrow_and_update()) != target_now {
                    return;
                }
            }
        };
        let streamed = async {
            match &target_now {
                None => std::future::pending().await,
                Some(Target::Rtmp { destination, bitrate }) => {
                    restream::stream(
                        destination,
                        *bitrate,
                        link.panorama.subscribe(),
                        restream::Audio::Pcm(&audio_url),
                        hub.network.stream_sent(&camera),
                    )
                    .await
                }
                Some(Target::VirtualCamera(device)) => {
                    let sink = AudioSink::load(&camera)
                        .await
                        .inspect_err(|e| tracing::warn!("{camera}'s virtual camera has no sound: {e:#}"))
                        .ok();
                    restream::to_virtual_camera(
                        device,
                        sink.as_ref().map(|sink| sink.name.as_str()),
                        link.panorama.subscribe(),
                        restream::Audio::Pcm(&audio_url),
                    )
                    .await
                }
            }
        };
        tokio::select! {
            result = streamed => {
                if let Err(e) = result {
                    tracing::warn!("restreaming {camera}: {e:#}");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
            _ = changed => tracing::info!("restreaming {camera} again with the new settings"),
        }
    }
}
