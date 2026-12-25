//! Business service -> physical link requirements.
//!
//! A missing required link fails immediately with a protocol-specific reason
//! instead of silently falling back to another medium.
use crate::{Result, protocol::service, transport::link::LinkKind};

/// MiShare error code used for a missing file-transfer link.
const MISHARE_P2P_CONFLICT: i32 = 36018;

/// Refuse a business operation whose required medium is absent.
pub(crate) fn check(service: &str, kind: LinkKind) -> Result<()> {
    let requires_lan_or_direct = matches!(
        service,
        service::MISHARE_BASIC
            | service::MISHARE_TRANSFER
            | service::PC_MISHARE_BASIC
            | service::PC_MISHARE_TRANSFER
    );
    if !requires_lan_or_direct || matches!(kind, LinkKind::Lan | LinkKind::Direct) {
        return Ok(());
    }
    anyhow::bail!("missing LAN or Wi-Fi Direct link ({MISHARE_P2P_CONFLICT})")
}
