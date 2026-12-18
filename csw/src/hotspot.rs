//! The camera's Wi-Fi network: an open one named for the camera, hosted
//! while it has had no base station for a while (or since it started), and
//! while a session recorded without one is open, so a phone can control it
//! from its web page (see [`crate::web`]).
//!
//! NetworkManager hosts it, handing out addresses and answering names. The
//! names phones check their connection with answer with the camera's
//! address, so they show the camera's page as the network's sign-in page;
//! others go unanswered, so a phone keeps using its mobile data for them.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use tokio::process::Command;
use tokio::sync::watch;

/// The camera's address on its network. Not 10.42.0.0/24, which base
/// stations sharing their connection with the cameras use.
pub const ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 168, 73, 1);
const CONNECTION: &str = "arctos-hotspot";
/// How long the camera goes without a base station before hosting its
/// network.
const WITHOUT_BASE_STATION: Duration = Duration::from_secs(120);
const CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// Half seconds to wait for the Wi-Fi interface once the radio is on.
const WIFI_WAIT_CHECKS: usize = 20;
const DNSMASQ_CONFIG: &str = "/etc/NetworkManager/dnsmasq-shared.d/arctos-recorder.conf";
/// The names Android, Apple, Windows, Firefox and Linux desktops check
/// their connection with.
const CONNECTIVITY_CHECKS: [&str; 13] = [
    "connectivitycheck.gstatic.com",
    "connectivitycheck.android.com",
    "clients1.google.com",
    "clients3.google.com",
    "www.google.com",
    "captive.apple.com",
    "www.apple.com",
    "www.msftconnecttest.com",
    "www.msftncsi.com",
    "detectportal.firefox.com",
    "nmcheck.gnome.org",
    "connectivity-check.ubuntu.com",
    "network-test.debian.org",
];

pub async fn run(camera: String, base_connected: watch::Receiver<bool>, busy: watch::Receiver<bool>) {
    let mut without_since = Instant::now();
    let mut last_error = None;
    loop {
        // Read afresh each time, so a network NetworkManager or anyone else
        // took down is brought back.
        let up = is_up().await;
        let connected = *base_connected.borrow();
        if connected {
            without_since = Instant::now();
        }
        let wanted = *busy.borrow() || (!connected && (up || without_since.elapsed() >= WITHOUT_BASE_STATION));
        if wanted != up {
            let changed = if wanted { start(&camera).await } else { stop().await };
            match changed {
                Ok(()) => {
                    last_error = None;
                    if wanted {
                        tracing::info!("hosting the Wi-Fi network \"{camera}\" at http://{ADDRESS}/");
                    } else {
                        tracing::info!("stopped hosting the Wi-Fi network");
                    }
                }
                Err(error) => {
                    let error = format!("{error:#}");
                    if last_error.as_ref() != Some(&error) {
                        tracing::warn!("{} the Wi-Fi network: {error}", if wanted { "hosting" } else { "stopping" });
                        last_error = Some(error);
                    }
                }
            }
        }
        tokio::time::sleep(CHECK_INTERVAL).await;
    }
}

async fn start(camera: &str) -> Result<()> {
    let config: String = CONNECTIVITY_CHECKS
        .iter()
        .map(|name| format!("address=/{name}/{ADDRESS}\n"))
        .collect();
    if tokio::fs::read_to_string(DNSMASQ_CONFIG).await.ok().as_deref() != Some(&config) {
        tokio::fs::create_dir_all(std::path::Path::new(DNSMASQ_CONFIG).parent().expect("a directory")).await?;
        tokio::fs::write(DNSMASQ_CONFIG, config).await?;
    }
    nmcli(&["radio", "wifi", "on"]).await?;
    // The interface takes a moment to come up after the radio does.
    for _ in 0..WIFI_WAIT_CHECKS {
        let devices = nmcli(&["-t", "-f", "DEVICE,STATE", "device"]).await?;
        if devices.lines().any(|line| line.starts_with("wlan0:") && line != "wlan0:unavailable") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Made afresh, so it is always as below.
    let _ = nmcli(&["connection", "delete", CONNECTION]).await;
    let address = format!("{ADDRESS}/24");
    nmcli(&[
        "connection", "add",
        "type", "wifi",
        "ifname", "wlan0",
        "con-name", CONNECTION,
        "autoconnect", "no",
        "ssid", camera,
        "802-11-wireless.mode", "ap",
        "802-11-wireless.band", "bg",
        "802-11-wireless.channel", "6",
        "ipv4.method", "shared",
        "ipv4.addresses", &address,
        "ipv6.method", "disabled",
    ])
    .await?;
    nmcli(&["connection", "up", CONNECTION]).await?;
    Ok(())
}

async fn stop() -> Result<()> {
    nmcli(&["connection", "down", CONNECTION]).await?;
    Ok(())
}

async fn is_up() -> bool {
    nmcli(&["-t", "-f", "NAME", "connection", "show", "--active"])
        .await
        .is_ok_and(|active| active.lines().any(|name| name == CONNECTION))
}

async fn nmcli(arguments: &[&str]) -> Result<String> {
    let output = Command::new("nmcli").args(arguments).output().await?;
    ensure!(
        output.status.success(),
        "nmcli {}: {}",
        arguments.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
