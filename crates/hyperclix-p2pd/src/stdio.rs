//! Single-shot JSON stdin/stdout fallback (for unprivileged dev via `pkexec`).
use crate::{
    lease::{LeaseRequest, establish_lease},
    net::{ensure_net_capabilities, validate_params},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Write},
    net::Ipv4Addr,
};
use tokio::io::{AsyncBufReadExt, BufReader};

#[derive(Deserialize)]
struct StdioRequest {
    station: String,
    ssid: String,
    password: String,
    client_ip: Option<Ipv4Addr>,
    #[serde(default)]
    server_mac: Option<String>,
    #[serde(default)]
    channel: Option<u32>,
    timeout_ms: u64,
}

#[derive(Serialize)]
struct StdioResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    interface: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_ip: Option<Ipv4Addr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub(crate) async fn run() {
    let (nl_conn, nl_handle, _) = match rtnetlink::new_connection() {
        Ok(parts) => parts,
        Err(error) => {
            emit(&StdioResponse {
                ok: false,
                interface: None,
                local_ip: None,
                error: Some(format!("failed to open rtnetlink: {error}")),
            });
            std::process::exit(1);
        }
    };
    tokio::spawn(nl_conn);

    if let Err(error) = run_session(&nl_handle).await {
        emit(&StdioResponse {
            ok: false,
            interface: None,
            local_ip: None,
            error: Some(format!("{error:#}")),
        });
        std::process::exit(1);
    }
}

fn emit(response: &StdioResponse) {
    if let Ok(line) = serde_json::to_string(response) {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    }
}

async fn run_session(nl: &rtnetlink::Handle) -> Result<()> {
    ensure_net_capabilities()?;

    let mut stdin = BufReader::new(tokio::io::stdin());
    let mut line = String::new();
    let n = stdin
        .read_line(&mut line)
        .await
        .context("failed to read P2P helper join request")?;
    ensure!(n > 0, "no P2P join request received");
    let request: StdioRequest =
        serde_json::from_str(&line).context("failed to parse P2P join request JSON")?;
    validate_params(&request.station, &request.ssid, &request.password)?;
    let server_mac = request.server_mac.as_deref().unwrap_or_default();
    let channel = request.channel.unwrap_or(0);

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let lease_id = format!("stdio-{}", std::process::id());
    let mut cancel_line = String::new();
    let mut lease = tokio::select! {
        res = establish_lease(
            nl,
            LeaseRequest {
                lease_id: &lease_id,
                owner: "stdio".into(),
                station: &request.station,
                ssid: &request.ssid,
                password: &request.password,
                client_ip: request.client_ip,
                server_mac,
                channel,
                timeout_ms: request.timeout_ms,
            },
        ) => res?,
        _ = tokio::signal::ctrl_c() => return Ok(()),
        _ = async {
            match &mut sigterm {
                Some(sig) => { sig.recv().await; }
                None => std::future::pending::<()>().await,
            }
        } => return Ok(()),
        read = stdin.read_line(&mut cancel_line) => match read {
            Ok(0) | Err(_) => return Ok(()),
            Ok(_) if cancel_line.trim() == "close" => return Ok(()),
            Ok(_) => return Ok(()),
        },
    };

    emit(&StdioResponse {
        ok: true,
        interface: Some(lease.vif.clone()),
        local_ip: Some(lease.local_ip),
        error: None,
    });

    let mut cmd_line = String::new();
    loop {
        cmd_line.clear();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = async {
                match &mut sigterm {
                    Some(sig) => { sig.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => break,
            read = stdin.read_line(&mut cmd_line) => match read {
                Ok(0) | Err(_) => break,
                Ok(_) if cmd_line.trim() == "close" => break,
                Ok(_) => {}
            },
        }
    }
    lease.teardown(Some(nl)).await;
    Ok(())
}
