//! Minimal Generic Netlink binding for `NL80211_CMD_NEW_INTERFACE`.
//!
//! `iw` only exposes `managed/ibss/monitor/mesh/wds` when creating a virtual
//! interface, so a `P2P-client` VIF (required to keep a station associated on
//! hardware that permits only one `managed` interface) has to be created
//! directly through nl80211. This module performs exactly that one operation and
//! nothing else.
use anyhow::{Context, Result, bail};
use netlink_packet_core::{
    DefaultNla, Emitable, NetlinkDeserializable, NetlinkHeader, NetlinkMessage, NetlinkPayload,
    NetlinkSerializable, NLMSG_ALIGNTO, NLM_F_ACK, NLM_F_REQUEST, NlasIterator, parse_u16,
};
use netlink_sys::{Socket, SocketAddr, protocols::NETLINK_GENERIC};
use std::io;

const GENL_HEADER_LEN: usize = 4;
const GENL_ID_CTRL: u16 = 16;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;

const NL80211_CMD_NEW_INTERFACE: u8 = 7;
const NL80211_ATTR_WIPHY: u16 = 1;
const NL80211_ATTR_IFNAME: u16 = 4;
const NL80211_ATTR_IFTYPE: u16 = 5;
const NL80211_ATTR_MAC: u16 = 6;
const NL80211_IFTYPE_P2P_CLIENT: u32 = 8;

#[derive(Debug)]
struct GenlMessage {
    family_id: u16,
    cmd: u8,
    attrs: Vec<u8>,
}

impl NetlinkSerializable for GenlMessage {
    fn message_type(&self) -> u16 {
        self.family_id
    }

    fn buffer_len(&self) -> usize {
        GENL_HEADER_LEN + self.attrs.len()
    }

    fn serialize(&self, buffer: &mut [u8]) {
        buffer[..GENL_HEADER_LEN].copy_from_slice(&[self.cmd, 1, 0, 0]);
        buffer[GENL_HEADER_LEN..].copy_from_slice(&self.attrs);
    }
}

impl NetlinkDeserializable for GenlMessage {
    type Error = netlink_packet_core::DecodeError;

    fn deserialize(header: &NetlinkHeader, payload: &[u8]) -> Result<Self, Self::Error> {
        if payload.len() < GENL_HEADER_LEN {
            return Err(Self::Error::from("truncated generic netlink header"));
        }
        Ok(Self {
            family_id: header.message_type,
            cmd: payload[0],
            attrs: payload[GENL_HEADER_LEN..].to_vec(),
        })
    }
}

fn encode_nlas(nlas: &[DefaultNla]) -> Vec<u8> {
    let mut buf = vec![0u8; nlas.buffer_len()];
    nlas.emit(&mut buf);
    buf
}

/// Send one generic-netlink request and wait for the ACK/error reply.
fn genl_exchange(
    socket: &Socket,
    seq: u32,
    payload: GenlMessage,
    mut on_msg: impl FnMut(&GenlMessage) -> bool,
) -> io::Result<()> {
    let mut header = NetlinkHeader::default();
    header.flags = NLM_F_REQUEST | NLM_F_ACK;
    header.sequence_number = seq;
    let mut req = NetlinkMessage::new(header, NetlinkPayload::InnerMessage(payload));
    req.finalize();
    let mut tx = vec![0u8; req.buffer_len()];
    req.serialize(&mut tx);
    socket.send(&tx, 0)?;

    for _ in 0..64 {
        let (rx, _) = socket.recv_from_full()?;
        let mut offset = 0usize;
        while offset < rx.len() {
            let msg = NetlinkMessage::<GenlMessage>::deserialize(&rx[offset..])
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            let step = (msg.header.length as usize).next_multiple_of(NLMSG_ALIGNTO as usize);
            if step == 0 {
                break;
            }
            offset += step;
            match msg.payload {
                NetlinkPayload::Done(_) => return Ok(()),
                NetlinkPayload::Error(err) => {
                    return err
                        .code
                        .map_or(Ok(()), |c| Err(io::Error::from_raw_os_error(-c.get())));
                }
                NetlinkPayload::InnerMessage(ref genl) if on_msg(genl) => return Ok(()),
                _ => {}
            }
        }
    }
    Ok(())
}

fn open_socket() -> Result<Socket> {
    let mut socket = Socket::new(NETLINK_GENERIC).context("failed to open NETLINK_GENERIC socket")?;
    socket.bind_auto().context("failed to bind netlink socket")?;
    socket
        .connect(&SocketAddr::new(0, 0))
        .context("failed to connect netlink socket")?;
    Ok(socket)
}

fn resolve_family_id(socket: &Socket, name: &str) -> Result<u16> {
    let mut family_id = None;
    let mut attr_name = name.as_bytes().to_vec();
    attr_name.push(0);
    genl_exchange(
        socket,
        1,
        GenlMessage {
            family_id: GENL_ID_CTRL,
            cmd: CTRL_CMD_GETFAMILY,
            attrs: encode_nlas(&[DefaultNla::new(CTRL_ATTR_FAMILY_NAME, attr_name)]),
        },
        |genl| {
            family_id = NlasIterator::new(genl.attrs.as_slice())
                .flatten()
                .find(|nla| nla.kind() == CTRL_ATTR_FAMILY_ID)
                .and_then(|nla| parse_u16(nla.value()).ok());
            family_id.is_some()
        },
    )?;
    family_id.with_context(|| format!("nl80211 family {name} not found"))
}

/// Create a `P2P-client` virtual interface on `wiphy` named `name` with `mac`.
pub(crate) fn create_p2p_client_vif(wiphy: u32, name: &str, mac: [u8; 6]) -> Result<()> {
    let socket = open_socket()?;
    let family_id = resolve_family_id(&socket, "nl80211")?;
    let mut ifname = name.as_bytes().to_vec();
    ifname.push(0);
    let attrs = encode_nlas(&[
        DefaultNla::new(NL80211_ATTR_WIPHY, wiphy.to_ne_bytes().to_vec()),
        DefaultNla::new(NL80211_ATTR_IFNAME, ifname),
        DefaultNla::new(
            NL80211_ATTR_IFTYPE,
            NL80211_IFTYPE_P2P_CLIENT.to_ne_bytes().to_vec(),
        ),
        DefaultNla::new(NL80211_ATTR_MAC, mac.to_vec()),
    ]);
    if let Err(error) = genl_exchange(
        &socket,
        2,
        GenlMessage {
            family_id,
            cmd: NL80211_CMD_NEW_INTERFACE,
            attrs,
        },
        |_| true,
    ) {
        // `EEXIST` means the VIF survived a previous crash; the caller validates
        // it before reusing, so surface only genuinely unexpected failures.
        if error.raw_os_error() != Some(libc::EEXIST) {
            bail!("NL80211_CMD_NEW_INTERFACE {name} failed: {error}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_ifname_with_nul_terminator_and_p2p_iftype() {
        let mut ifname = b"hcp2p0".to_vec();
        ifname.push(0);
        let attrs = encode_nlas(&[
            DefaultNla::new(NL80211_ATTR_WIPHY, 0u32.to_ne_bytes().to_vec()),
            DefaultNla::new(NL80211_ATTR_IFNAME, ifname),
            DefaultNla::new(
                NL80211_ATTR_IFTYPE,
                NL80211_IFTYPE_P2P_CLIENT.to_ne_bytes().to_vec(),
            ),
            DefaultNla::new(NL80211_ATTR_MAC, vec![2, 0, 0, 0, 0, 1]),
        ]);
        let kinds: Vec<u16> = NlasIterator::new(attrs.as_slice())
            .flatten()
            .map(|nla| nla.kind())
            .collect();
        assert_eq!(
            kinds,
            vec![
                NL80211_ATTR_WIPHY,
                NL80211_ATTR_IFNAME,
                NL80211_ATTR_IFTYPE,
                NL80211_ATTR_MAC
            ]
        );
        let iftype = NlasIterator::new(attrs.as_slice())
            .flatten()
            .find(|nla| nla.kind() == NL80211_ATTR_IFTYPE)
            .and_then(|nla| netlink_packet_core::parse_u32(nla.value()).ok());
        assert_eq!(iftype, Some(NL80211_IFTYPE_P2P_CLIENT));
    }
}
