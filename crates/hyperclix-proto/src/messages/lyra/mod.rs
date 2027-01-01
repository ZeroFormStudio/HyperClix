//! Typed Lyra physical/logical envelopes.
mod logical;
mod physical;

pub use logical::{
    AuthExchange, LogicalBody, LogicalClose, LogicalEnvelope, LogicalFrame, LogicalSync,
    ServiceRequest, ServiceResponse, decode_quick_peer_port, encode_user_info,
    make_service_request, make_service_response,
};
pub use physical::{PhysicalBody, PhysicalFrame, PhysicalHeartbeatAck, PhysicalSyncReply};

use crate::wire::lyra as pb;
use prost::Message as _;
use rand::RngCore;
use sha2::{Digest, Sha256};

pub const MEDIUM_BLE: u64 = 0x02;
pub const MEDIUM_P2P: u64 = 0x20;
pub const MEDIUM_LAN: u64 = 0x80;
pub const MEDIUM_LAN1: u64 = 0x100;

const UID_NONCE_LEN: usize = 8;

fn uid_digest(uid: &str, nonce: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(nonce)
        .chain_update(Sha256::digest(uid.as_bytes()))
        .finalize()
        .into()
}

pub fn uid_feature(uid: &str) -> Vec<u8> {
    let mut nonce = vec![0; UID_NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let digest = uid_digest(uid, &nonce);
    pb::UidFeature {
        nonce: Some(nonce),
        digest: Some(digest.to_vec()),
    }
    .encode_to_vec()
}

/// A peer's unauthenticated Sync hint, used only to diagnose a rejected handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UidFeatureStatus {
    Missing,
    Malformed,
    Match,
    Mismatch,
}

impl UidFeatureStatus {
    pub fn check(uid: &str, raw: Option<&[u8]>) -> Self {
        let Some(raw) = raw else {
            return Self::Missing;
        };
        let Ok(feature) = pb::UidFeature::decode(raw) else {
            return Self::Malformed;
        };
        if feature.nonce().len() != UID_NONCE_LEN || feature.digest().len() != 32 {
            return Self::Malformed;
        }
        if feature.digest() == uid_digest(uid, feature.nonce()) {
            Self::Match
        } else {
            Self::Mismatch
        }
    }
}
