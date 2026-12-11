//! Sandboxed non-root Wi-Fi Direct GC daemon (`hyperclix-p2pd`, P1 architecture).
//!
//! Creates an isolated concurrent virtual interface (`hcp2p0..7`), runs a private
//! `wpa_supplicant` + built-in `AF_PACKET` DHCPv4 (`dhcproto` + `etherparse`) and
//! configures the interface strictly via `rtnetlink`. Host primary Wi-Fi (`wlp1s0`),
//! default route, DNS, and system `wpa_supplicant` are NEVER touched.

mod dbus;
mod dhcp;
mod lease;
mod net;
mod nl80211;
mod stdio;
mod wpa;

use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "hyperclix-p2pd",
    version,
    about = "HyperClix sandboxed Wi-Fi Direct GC helper daemon (System D-Bus + --stdio fallback)"
)]
struct Cli {
    /// Run as System D-Bus service `xyz.zeroform.HyperClix.P2P` (default).
    #[arg(long, conflicts_with = "stdio")]
    daemon: bool,
    /// Run in single-shot JSON stdio mode (dev fallback via pkexec).
    #[arg(long, conflicts_with = "daemon")]
    stdio: bool,
    /// Seconds with zero active leases before daemon auto-exits (0 disables auto-exit).
    #[arg(long, default_value_t = 30)]
    idle_timeout_secs: u64,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if cli.stdio {
        stdio::run().await;
    } else if let Err(error) = dbus::run(cli.idle_timeout_secs).await {
        eprintln!("[hyperclix-p2pd] fatal: {error:#}");
        std::process::exit(1);
    }
}
